# rpi-stdio

Byte-oriented stdout support for adapters that exclusively own their standard
streams. It opens inherited pipes for cancellable writes on Unix and Windows.
Ordinary stdout files retain Tokio's file output path. Pipe settings are
restored when the output is dropped.

Adapters serialize their own frames and choose their own write timeouts and
shutdown policy. The library applies a timeout to each write or flush that
stops making progress. It owns no sessions, queues, RPC state or framing.
