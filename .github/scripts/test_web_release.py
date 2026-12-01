import argparse
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location("web_release", Path(__file__).with_name("web-release.py"))
web = importlib.util.module_from_spec(spec)
spec.loader.exec_module(web)


class WebReleaseTests(unittest.TestCase):
    def test_missing_frontend_resources_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "index.html").write_text('<script src="/assets/app.js"></script>')
            with self.assertRaises(ValueError):
                web.frontend_inventory(root)
            (root / "assets").mkdir()
            (root / "assets/app.js").write_text("web")
            self.assertEqual(set(web.frontend_inventory(root)), {"index.html", "assets/app.js"})

    def test_all_platforms_must_share_source_and_frontend_before_upload(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            args = argparse.Namespace(output=directory, source_ref="a" * 40,
                                      tag="rpi-web-v0.1.0", repository="pi-rust/rpi-package")
            fragments = []
            for target in sorted(web.assets.WEB_TARGETS):
                path = root / f"{target}.zip"
                path.write_bytes(target.encode())
                fragment = dict(schema_version=1, name="rpi-web", version="0.1.0", tag=args.tag,
                                repository="https://github.com/pi-rust/rpi-package", source_commit=args.source_ref,
                                target=target, frontend={"index.html": "same"},
                                distribution=web.assets.asset(path, args.repository, args.tag))
                fragments.append(fragment)
                web.assets.write_json(root / f"rpi-web.{target}.json", fragment)
            with mock.patch.object(web.assets, "check_tag_source"), \
                    mock.patch.object(web.assets, "command", return_value='{"assets":[]}'), \
                    mock.patch.object(web.subprocess, "run") as upload:
                web.publish(args)
                self.assertEqual(len(upload.call_args_list), 2)
                self.assertIn("rpi-web-release.json", upload.call_args_list[-1].args[0][-1])
                # A completed GNU matrix must not publish a release that is
                # still missing its newly supported musl archive.
                musl = root / "rpi-web.x86_64-unknown-linux-musl.json"
                original = musl.read_bytes()
                musl.unlink()
                upload.reset_mock()
                with self.assertRaises(ValueError):
                    web.publish(args)
                upload.assert_not_called()
                musl.write_bytes(original)
                fragments[0]["frontend"] = {"index.html": "different"}
                web.assets.write_json(root / f"rpi-web.{fragments[0]['target']}.json", fragments[0])
                upload.reset_mock()
                with self.assertRaises(ValueError):
                    web.publish(args)
                upload.assert_not_called()

    def test_release_check_accepts_stable_and_preview_tags(self):
        args = argparse.Namespace(source_ref="a" * 40, repository="pi-rust/rpi-extension")
        with mock.patch.object(web.assets, "check_tag_source") as check_source, \
                mock.patch.object(web.assets, "command", return_value='{"assets":[]}') as release_view:
            for tag in ("rpi-web-v0.1.0", "rpi-web-v0.1.89-preview"):
                with self.subTest(tag=tag):
                    args.tag = tag
                    self.assertEqual(web.existing_release_assets(args), [])
                    check_source.assert_called_with(args.repository, tag, args.source_ref)
        release_view.assert_called_with("gh", "release", "view", args.tag, "--repo", args.repository, "--json", "assets")

    def test_release_check_rejects_other_tag_suffixes(self):
        for tag in ("rpi-web-v0.1.89-rc", "rpi-web-v0.1.89-preview-2", "0.1.89-preview"):
            with self.subTest(tag=tag), self.assertRaisesRegex(ValueError, "Invalid Web release tag"):
                web.existing_release_assets(argparse.Namespace(tag=tag))

    def test_release_check_explains_missing_release(self):
        args = argparse.Namespace(tag="rpi-web-v0.1.89-preview", source_ref="a" * 40,
                                  repository="pi-rust/rpi-extension")
        with mock.patch.object(web.assets, "check_tag_source"), \
                mock.patch.object(web.assets, "command", side_effect=subprocess.CalledProcessError(1, "gh")):
            with self.assertRaisesRegex(ValueError, "Ensure the release exists for the tag"):
                web.existing_release_assets(args)

    def test_missing_platform_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            args = argparse.Namespace(output=directory, source_ref="a" * 40)
            with self.assertRaises(ValueError):
                web.publish(args)

    def test_web_mirror_uses_release_manifest_and_shared_key_layout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tag = "rpi-web-v0.1.0"
            archive = root / "rpi-web-standalone-0.1.0-x86_64-unknown-linux-gnu.tar.gz"
            archive.write_bytes(b"web-release")
            distribution = web.assets.asset(archive, "pi-rust/rpi-package", tag)
            web.assets.write_json(root / "rpi-web-release.json", {
                "schema_version": 1,
                "name": "rpi-web",
                "version": "0.1.0",
                "tag": tag,
                "targets": {"x86_64-unknown-linux-gnu": distribution},
            })
            files = web.mirror_files(root, tag)
            self.assertEqual([path.name for _, path in files], [archive.name, "rpi-web-release.json"])
            self.assertEqual(
                web.assets._object_key(tag, files[0][1]),
                f"rpi-package/releases/{tag}/{archive.name}",
            )

    def test_web_mirror_retry_does_not_need_local_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            args = argparse.Namespace(output=directory, tag="rpi-web-v0.1.0", dry_run=False,
                                      source_ref="a" * 40, repository="pi-rust/rpi-package")
            archive = root / "rpi-web-standalone-0.1.0-linux-x86_64.tar.gz"
            archive.write_bytes(b"published Web archive")
            manifest = {
                "schema_version": 1, "tag": args.tag, "source_commit": args.source_ref,
                "repository": f"https://github.com/{args.repository}",
                "targets": {"target": web.assets.asset(archive, args.repository, args.tag)},
            }
            remote = {archive.name: archive.read_bytes(), "rpi-web-release.json": json.dumps(manifest).encode()}
            archive.unlink()
            uploaded = []

            def download(repository, tag, destination):
                destination.write_bytes(remote[destination.name])

            def upload(config, tag, path):
                self.assertEqual(tag, args.tag)
                uploaded.append((path.name, path.read_bytes()))

            with mock.patch.object(web.assets, "rustfs_configuration", return_value={"RPI_CDN_BASE_URL": ""}), \
                    mock.patch.object(web.assets, "check_tag_source"), \
                    mock.patch.object(web.assets, "_download_release_asset", side_effect=download), \
                    mock.patch.object(web.assets, "_mirror_object", side_effect=upload):
                web.mirror(args)
            self.assertEqual(uploaded, list(remote.items()))

    def test_web_mirror_rejects_wrong_manifest_tag(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            web.assets.write_json(root / "rpi-web-release.json", {"tag": "rpi-web-v0.1.0", "targets": {}})
            with self.assertRaises(ValueError):
                web.mirror_files(root, "rpi-web-v0.1.1")

    def test_web_tag_selection_does_not_enter_extension_pipeline(self):
        spec = importlib.util.spec_from_file_location("tags", Path(__file__).with_name("select-release-tags.py"))
        tags = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tags)
        metadata = {"workspace_members": ["web"], "packages": [dict(id="web", name="rpi-web", version="0.1.0",
                    publish=None, targets=[{"crate_types": ["bin"]}])]}
        refs = {"refs/tags/rpi-web-v0.1.0": "tag", "refs/tags/rpi-web-v0.1.0^{}": "commit"}
        self.assertEqual(tags.select_web(metadata, refs, "commit"), "rpi-web-v0.1.0")
        self.assertEqual(tags.select(metadata, refs, "commit"), [])
        self.assertEqual(tags.select_web(metadata, refs, "other"), "")
        metadata["packages"][0]["targets"].append({"crate_types": ["cdylib", "rlib"]})
        self.assertEqual(tags.select(metadata, refs, "commit"), [])
        self.assertEqual(tags.select_web(metadata, refs, "commit"), "rpi-web-v0.1.0")


if __name__ == "__main__":
    unittest.main()
