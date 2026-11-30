import argparse
import importlib.util
import json
import pathlib
import re
import tarfile
import tempfile
import unittest
import urllib.error
from unittest import mock
import zipfile

spec = importlib.util.spec_from_file_location("prebuilt_assets", pathlib.Path(__file__).with_name("prebuilt-assets.py"))
assets = importlib.util.module_from_spec(spec)
spec.loader.exec_module(assets)


class PrebuiltAssetsTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)
        self.tag = "rpi-demo-v1.2.3"
        self.args = argparse.Namespace(output=str(self.root), tags=json.dumps([self.tag]),
                                      source_ref="a" * 40, bundle_tag="rpi-packages-aaaaaaaaaaaa",
                                      repository="pi-rust/rpi-package", web_tag=None, require_config=False)
        self.sdk = {"version": "0.3.20", "plugin_abi": 4}
        for target in sorted(assets.TARGETS):
            archive = self.root / f"rpi-demo-1.2.3-{target}.zip"
            library = self.root / "rpi_demo.dll"
            library.write_bytes(target.encode())
            assets.archive_library(library, archive)
            distribution = assets.asset(archive, self.args.repository, self.tag)
            distribution["library"] = {"path": library.name, "sha256": assets.digest(library)}
            assets.write_json(self.root / f"rpi-demo.{target}.json", {
                "schema_version": 1, "name": "rpi-demo", "version": "1.2.3",
                "repository": "https://github.com/pi-rust/rpi-package", "tag": self.tag,
                "source_commit": self.args.source_ref, "sdk": self.sdk,
                "target": target, "distribution": distribution,
            })
            if target not in assets.BUNDLE_TARGETS:
                continue
            bundle = self.root / f"bundle-{target}.zip"
            bridge = self.root / f"bridge-{target}.zip"
            mcp_bridge = self.root / f"mcp-bridge-{target}.zip"
            bundle.write_bytes(b"bundle")
            bridge.write_bytes(b"bridge")
            mcp_bridge.write_bytes(b"mcp-bridge")
            assets.write_json(self.root / f"bundle.{target}.json", {
                "schema_version": 1, "target": target, "source_commit": self.args.source_ref,
                "tag": self.args.bundle_tag, "packages": [],
                "archive": assets.asset(bundle, self.args.repository, self.args.bundle_tag),
                "acp_bridge": assets.asset(bridge, self.args.repository, self.args.bundle_tag),
                "mcp_bridge": assets.asset(mcp_bridge, self.args.repository, self.args.bundle_tag),
            })

    def edit_fragment(self, **changes):
        path = next(self.root.glob("rpi-demo.*.json"))
        fragment = json.loads(path.read_text())
        fragment.update(changes)
        assets.write_json(path, fragment)

    def test_platform_slug_keeps_musl_separate_from_gnu(self):
        self.assertEqual(assets.platform_slug("x86_64-unknown-linux-gnu"), "linux-x86_64")
        self.assertEqual(assets.platform_slug("x86_64-unknown-linux-musl"), "linux-x86_64-musl")
        self.assertEqual(assets.platform_slug("aarch64-apple-darwin"), "macos-aarch64")

    def test_workspace_declarations_keep_voice_off_musl(self):
        metadata = assets.workspace_metadata()
        by_name = {package["name"]: assets.package_supported_targets(package)
                    for package in metadata["packages"]}
        self.assertNotIn("x86_64-unknown-linux-musl", by_name["rpi-voice"])
        self.assertIn("x86_64-unknown-linux-musl", by_name["rpi-goal"])
        self.assertEqual(by_name["rpi-web"], assets.WEB_TARGETS)
        for package in metadata["packages"]:
            if package["id"] in metadata["workspace_members"] and any("cdylib" in target["crate_types"] for target in package["targets"]):
                if package.get("publish") == []:
                    # Source-only experimental DLLs must opt out of every
                    # automatic prebuilt target, not invent musl support.
                    self.assertEqual(by_name[package["name"]], set(), package["name"])
                elif package["name"] != "rpi-voice":
                    self.assertIn("x86_64-unknown-linux-musl", by_name[package["name"]], package["name"])

    def test_crate_metadata_controls_musl_support(self):
        gnu_only = {"name": "rpi-voice", "metadata": {"rpi": {"prebuilt": {
            "supported-targets": sorted(assets.GNU_TARGETS),
        }}}}
        musl = {"name": "rpi-goal", "metadata": {"rpi": {"prebuilt": {
            "supported-targets": sorted(assets.GNU_TARGETS | assets.MUSL_TARGETS),
        }}}}
        undeclared = {"name": "old-extension", "metadata": {}}
        self.assertEqual(assets.package_supported_targets(gnu_only), assets.GNU_TARGETS)
        self.assertEqual(assets.package_supported_targets(musl), assets.TARGETS)
        self.assertEqual(assets.package_supported_targets(undeclared), assets.GNU_TARGETS)
        self.assertEqual(assets.package_targets_by_name({"packages": [gnu_only]}, "rpi-voice"), assets.GNU_TARGETS)

    def test_complete_manifest_is_uploaded_after_all_archives(self):
        with mock.patch.object(assets, "release_exists", return_value=True), \
                mock.patch.object(assets, "check_tag_source"), \
                mock.patch.object(assets, "command", return_value='{"assets": []}'), \
                mock.patch.object(assets, "upload") as upload:
            assets.publish(self.args)
        self.assertEqual(upload.call_args_list[0].args[0], self.tag)
        self.assertEqual(len(upload.call_args_list[0].args[1]), len(assets.TARGETS))
        self.assertEqual(upload.call_args_list[1].args[1][0].name, "rpi-extension.json")
        manifest = json.loads(upload.call_args_list[1].args[1][0].read_text())
        self.assertEqual(set(manifest["targets"]), assets.TARGETS)
        self.assertEqual(manifest["version"], "1.2.3")
        self.assertEqual(manifest["sdk"], self.sdk)

    def test_package_only_publish_needs_no_bundle_and_uploads_manifest_last(self):
        self.args.packages_only = True
        for path in self.root.glob("bundle.*.json"):
            path.unlink()
        with mock.patch.object(assets, "release_exists", return_value=True), \
                mock.patch.object(assets, "check_tag_source"), \
                mock.patch.object(assets, "command", return_value='{"assets": []}'), \
                mock.patch.object(assets, "upload") as upload:
            assets.publish(self.args)
        self.assertEqual(len(upload.call_args_list), 2)
        self.assertEqual(len(upload.call_args_list[0].args[1]), len(assets.TARGETS))
        self.assertEqual(upload.call_args_list[1].args[1][0].name, "rpi-extension.json")

    def test_package_only_publish_still_requires_all_supported_platforms(self):
        self.args.packages_only = True
        next(self.root.glob("rpi-demo.*.json")).unlink()
        self.assert_rejected_before_upload()

    def test_package_only_publish_rejects_empty_selection(self):
        self.args.packages_only = True
        self.args.tags = "[]"
        self.assert_rejected_before_upload()

    def test_package_only_publish_preserves_complete_releases(self):
        self.args.packages_only = True
        with mock.patch.object(assets, "release_exists", return_value=True), \
                mock.patch.object(assets, "check_tag_source"), \
                mock.patch.object(assets, "command", return_value='{"assets": [{"name":"rpi-extension.json"}]}'), \
                mock.patch.object(assets, "upload") as upload:
            assets.publish(self.args)
        upload.assert_not_called()

    def assert_rejected_before_upload(self):
        with mock.patch.object(assets, "upload") as upload:
            with self.assertRaises(ValueError):
                assets.publish(self.args)
            upload.assert_not_called()

    def test_missing_platform_never_publishes_a_partial_manifest(self):
        next(self.root.glob("rpi-demo.*.json")).unlink()
        self.assert_rejected_before_upload()

    def test_mixed_source_commits_are_rejected(self):
        self.edit_fragment(source_commit="b" * 40)
        self.assert_rejected_before_upload()

    def test_mixed_sdk_abi_is_rejected(self):
        self.edit_fragment(sdk={"version": "0.3.20", "plugin_abi": 5})
        self.assert_rejected_before_upload()

    def test_changed_archive_checksum_is_rejected(self):
        next(self.root.glob("rpi-demo-*.zip")).write_bytes(b"corrupted")
        self.assert_rejected_before_upload()

    def test_completed_releases_keep_their_original_assets_on_retry(self):
        with mock.patch.object(assets, "release_exists", return_value=True), \
                mock.patch.object(assets, "check_tag_source"), \
                mock.patch.object(assets, "command", return_value='{"assets": [{"name":"rpi-extension.json"},{"name":"rpi-packages.json"}]}'), \
                mock.patch.object(assets, "upload") as upload:
            assets.publish(self.args)
            upload.assert_not_called()

    def test_individual_archives_have_only_the_declared_library_at_root(self):
        library = self.root / "librpi_demo.so"
        library.write_bytes(b"native library")
        archive = self.root / "extension.tar.gz"
        assets.archive_library(library, archive)
        with tarfile.open(archive) as packaged:
            self.assertEqual(packaged.getnames(), [library.name])
            self.assertEqual(packaged.extractfile(library.name).read(), library.read_bytes())
        zip_archive = next(self.root.glob("rpi-demo-*.zip"))
        with zipfile.ZipFile(zip_archive) as packaged:
            self.assertEqual(packaged.namelist(), ["rpi_demo.dll"])

    def test_workflow_builds_every_target_required_by_the_manifest(self):
        workflow = pathlib.Path(__file__).parents[1] / "workflows/release-assets.yml"
        text = workflow.read_text()
        self.assertEqual(set(re.findall(r"target: ([a-z0-9_-]+)", text)), assets.GNU_TARGETS)
        self.assertIn("x86_64-unknown-linux-musl", text)
        self.assertIn("rust:alpine", text)

    def test_sdk_abi_comes_from_the_resolved_sdk_source(self):
        sdk_root = self.root / "sdk"
        (sdk_root / "src").mkdir(parents=True)
        (sdk_root / "src/lib.rs").write_text("pub const RPI_PLUGIN_ABI_VERSION_UNIFIED: u32 = 4;\n")
        package = {"id": "extension"}
        metadata = {
            "packages": [{"id": "sdk", "version": "0.3.20", "manifest_path": str(sdk_root / "Cargo.toml")}],
            "resolve": {"nodes": [{"id": "extension", "deps": [{"name": "rpi_plugin_sdk", "pkg": "sdk"}]}]},
        }
        self.assertEqual(assets.sdk_identity(package, metadata), self.sdk)
        (sdk_root / "src/lib.rs").write_text("// unknown SDK ABI\n")
        with self.assertRaises(ValueError):
            assets.sdk_identity(package, metadata)

    def test_tag_selection_uses_exact_commit_and_handles_annotated_tags(self):
        tag_spec = importlib.util.spec_from_file_location("release_tags", pathlib.Path(__file__).with_name("select-release-tags.py"))
        selector = importlib.util.module_from_spec(tag_spec)
        tag_spec.loader.exec_module(selector)
        metadata = {"workspace_members": ["demo", "old", "tool", "core"], "packages": [
            {"id": "demo", "name": "rpi-demo", "version": "1.2.3", "publish": None, "targets": [{"crate_types": ["cdylib"]}]},
            {"id": "old", "name": "rpi-old", "version": "0.1.0", "publish": None, "targets": [{"crate_types": ["cdylib"]}]},
            {"id": "tool", "name": "installer", "version": "0.0.0", "publish": [], "targets": [{"crate_types": ["bin"]}]},
            {"id": "core", "name": "rpi-shared", "version": "0.1.0", "publish": None, "targets": [{"crate_types": ["lib"]}]},
        ]}
        refs = {"refs/tags/rpi-demo-v1.2.3": "tag-object", "refs/tags/rpi-demo-v1.2.3^{}": self.args.source_ref,
                "refs/tags/rpi-old-v0.1.0": "b" * 40, "refs/tags/installer-v0.0.0": self.args.source_ref,
                "refs/tags/rpi-shared-v0.1.0": self.args.source_ref}
        self.assertEqual(selector.select(metadata, refs, self.args.source_ref), [self.tag])

    def test_published_tag_must_point_to_the_exact_build_commit(self):
        with mock.patch.object(assets, "command", side_effect=[
            json.dumps({"object": {"type": "tag", "sha": "b" * 40}}),
            json.dumps({"object": {"type": "commit", "sha": self.args.source_ref}}),
        ]):
            assets.check_tag_source(self.args.repository, self.tag, self.args.source_ref)
        with mock.patch.object(assets, "command", return_value=json.dumps({"object": {"type": "commit", "sha": "b" * 40}})):
            with self.assertRaises(ValueError):
                assets.check_tag_source(self.args.repository, self.tag, self.args.source_ref)

    def test_rustfs_mirror_uses_shared_immutable_key_layout(self):
        archive = self.root / "rpi-demo-1.2.3-x86_64.zip"
        archive.write_bytes(b"release")
        distribution = assets.asset(archive, self.args.repository, self.tag)
        manifest_path = self.root / "manifests" / self.tag / "rpi-extension.json"
        assets.write_json(manifest_path, {"tag": self.tag, "targets": {"x86_64": distribution}})
        files = assets.mirror_files(self.root, [self.tag])
        self.assertEqual(assets._object_key(self.tag, files[0][1]),
                         f"rpi-package/releases/{self.tag}/{archive.name}")
        self.assertEqual(files[-1][1].name, "rpi-extension.json")

    def test_mirror_retry_uses_published_package_and_bundle_bytes(self):
        self.args.dry_run = False
        remote = {}
        expected_uploads = {}
        for tag, manifest_name, target in [
            (self.tag, "rpi-extension.json", {"distribution": b"published package"}),
            (self.args.bundle_tag, "rpi-packages.json",
             {"archive": b"published bundle", "acp_bridge": b"published ACP", "mcp_bridge": b"published MCP"}),
        ]:
            distributions = {}
            for kind, data in target.items():
                path = self.root / f"{kind}.zip"
                path.write_bytes(data)
                distributions[kind] = assets.asset(path, self.args.repository, tag)
                expected_uploads[tag, path.name] = data
                if kind != "acp_bridge":
                    remote[tag, path.name] = data
                    path.write_bytes(b"x" * len(data))
            published = {
                "schema_version": 1, "tag": tag, "source_commit": self.args.source_ref,
                "repository": f"https://github.com/{self.args.repository}",
                "targets": {"target": distributions.get("distribution", distributions)},
            }
            remote[tag, manifest_name] = json.dumps(published, indent=3).encode()
            expected_uploads[tag, manifest_name] = remote[tag, manifest_name]
            manifest_path = (self.root / "manifests" / tag / manifest_name
                             if tag == self.tag else self.root / manifest_name)
            assets.write_json(manifest_path, {**published, "targets": {}})

        downloads = []
        uploads = {}

        def download(repository, tag, destination):
            self.assertEqual(repository, self.args.repository)
            downloads.append((tag, destination.name))
            destination.write_bytes(remote[tag, destination.name])

        def upload(config, tag, path):
            uploads[tag, path.name] = path.read_bytes()

        with mock.patch.object(assets, "rustfs_configuration", return_value={"RPI_CDN_BASE_URL": ""}), \
                mock.patch.object(assets, "check_tag_source") as check_tag, \
                mock.patch.object(assets, "_download_release_asset", side_effect=download), \
                mock.patch.object(assets, "_mirror_object", side_effect=upload):
            assets.mirror(self.args)

        self.assertEqual(check_tag.call_args_list, [
            mock.call(self.args.repository, tag, self.args.source_ref)
            for tag in (self.tag, self.args.bundle_tag)
        ])
        self.assertCountEqual(downloads, remote.keys())
        self.assertEqual(uploads, expected_uploads)
        self.assertEqual(list(uploads), list(expected_uploads))

    def test_mirror_rejects_bad_release_bytes_before_upload(self):
        self.args.bundle_tag = "unused"
        self.args.dry_run = False
        archive = self.root / "package.zip"
        archive.write_bytes(b"published")
        distribution = assets.asset(archive, self.args.repository, self.tag)
        archive.unlink()
        manifest = {
            "schema_version": 1, "tag": self.tag, "source_commit": self.args.source_ref,
            "repository": f"https://github.com/{self.args.repository}",
            "targets": {"target": distribution},
        }

        def download(repository, tag, destination):
            if destination.suffix == ".json":
                destination.write_text(json.dumps(manifest))
            else:
                destination.write_bytes(b"corrupted")

        with mock.patch.object(assets, "rustfs_configuration", return_value={"RPI_CDN_BASE_URL": ""}), \
                mock.patch.object(assets, "check_tag_source"), \
                mock.patch.object(assets, "_download_release_asset", side_effect=download), \
                mock.patch.object(assets, "_mirror_object") as upload:
            with self.assertRaisesRegex(ValueError, "Archive checksum or size"):
                assets.mirror(self.args)
            original_url = distribution["url"]
            for url in (original_url.replace("/pi-rust/", "/wrong/"),
                        original_url.replace("/package.zip", "/../package.zip"),
                        original_url.replace("/package.zip", "/package*.zip")):
                with self.subTest(url=url):
                    distribution["url"] = url
                    with self.assertRaisesRegex(ValueError, "Invalid GitHub archive URL"):
                        assets.mirror(self.args)
            manifest["source_commit"] = "b" * 40
            with self.assertRaisesRegex(ValueError, "manifest does not match"):
                assets.mirror(self.args)
        upload.assert_not_called()

    def test_rustfs_configuration_skips_or_rejects_partial_settings(self):
        self.assertIsNone(assets.rustfs_configuration({}))
        with self.assertRaisesRegex(ValueError, "RPI_RUSTFS_SECRET_KEY"):
            assets.rustfs_configuration({
                "RPI_RUSTFS_ENDPOINT": "https://rustfs.example.invalid",
                "RPI_RUSTFS_BUCKET": "releases",
                "RPI_RUSTFS_ACCESS_KEY": "access",
            })

    def test_required_mirror_fails_when_disabled(self):
        self.args.require_config = True
        with mock.patch.dict("os.environ", clear=True):
            with self.assertRaisesRegex(ValueError, "RustFS mirror is not configured"):
                assets.mirror(self.args)

    def test_web_repair_selects_both_manifests(self):
        self.args.dry_run = False
        self.args.tags = "[]"
        self.args.bundle_tag = ""
        self.args.web_tag = "rpi-web-v0.1.100"
        config = {"RPI_CDN_BASE_URL": ""}
        with mock.patch.object(assets, "rustfs_configuration", return_value=config), \
                mock.patch.object(assets, "canonical_mirror_files", return_value=(entry for entry in ())) as files, \
                mock.patch.object(assets, "mirror_upload"):
            assets.mirror(self.args)
        files.assert_called_once_with(self.root, self.args.repository, self.args.source_ref, [
            (self.args.web_tag, "rpi-web-release.json"), (self.args.web_tag, "rpi-extension.json"),
        ])

    def test_mirror_rechecks_object_after_interrupted_upload(self):
        path = self.root / "release.zip"
        path.write_bytes(b"published bytes")
        methods = []
        stored = False

        def s3_request(config, method, key, **request):
            nonlocal stored
            methods.append(method)
            if method == "PUT":
                self.assertEqual(request["headers"]["if-none-match"], "*")
                self.assertEqual(request["headers"]["content-length"], str(path.stat().st_size))
                self.assertEqual(request["sha256"], assets.digest(path))
                self.assertEqual(request["data"].read(), path.read_bytes())
                if methods.count("PUT") == 1:
                    raise urllib.error.HTTPError("", 500, "busy", {}, None)
                stored = True
                raise TimeoutError("upload response was lost")
            if not stored:
                raise urllib.error.HTTPError("", 404, "missing", {}, None)
            response = mock.MagicMock()
            response.__enter__.return_value.headers = {
                "Content-Length": str(path.stat().st_size),
                "x-amz-meta-sha256": assets.digest(path),
            }
            return response

        with mock.patch.object(assets, "_s3_request", side_effect=s3_request), \
                mock.patch.object(assets.time, "sleep") as sleep:
            assets._mirror_object({}, self.tag, path)
        self.assertEqual(methods, ["HEAD", "PUT", "HEAD", "PUT", "HEAD"])
        self.assertEqual(sleep.call_args_list, [mock.call(1), mock.call(2)])

    def test_existing_legacy_object_must_match_its_bytes(self):
        import io

        path = self.root / "release.zip"
        path.write_bytes(b"published")
        head = mock.MagicMock()
        head.__enter__.return_value.headers = {"Content-Length": str(path.stat().st_size)}
        with mock.patch.object(assets, "_s3_request", side_effect=[head, io.BytesIO(b"different")]) as request:
            with self.assertRaisesRegex(ValueError, "different checksum"):
                assets._mirror_object({}, self.tag, path)
        self.assertEqual([call.args[1] for call in request.call_args_list], ["HEAD", "GET"])

    def test_rustfs_dry_run_lists_destinations_without_secrets(self):
        archive = self.root / "rpi-demo-1.2.3-x86_64.zip"
        archive.write_bytes(b"release")
        distribution = assets.asset(archive, self.args.repository, self.tag)
        assets.write_json(self.root / "manifests" / self.tag / "rpi-extension.json",
                          {"tag": self.tag, "targets": {"x86_64": distribution}})
        args = argparse.Namespace(output=str(self.root), tags=json.dumps([self.tag]),
                                 bundle_tag="unused", dry_run=True, require_config=False)
        env = {"RPI_RUSTFS_ENDPOINT": "https://rustfs.example.invalid",
               "RPI_RUSTFS_BUCKET": "releases", "RPI_RUSTFS_ACCESS_KEY": "access",
               "RPI_RUSTFS_SECRET_KEY": "do-not-print"}
        with mock.patch.dict("os.environ", env, clear=True), \
                mock.patch("builtins.print") as printed, \
                mock.patch.object(assets, "_download_release_asset") as download:
            assets.mirror(args)
        download.assert_not_called()
        output = " ".join(str(call) for call in printed.call_args_list)
        self.assertIn("s3://releases/rpi-package/releases/" + self.tag, output)
        self.assertNotIn("do-not-print", output)


if __name__ == "__main__":
    unittest.main()
