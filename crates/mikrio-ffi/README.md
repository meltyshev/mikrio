# mikrio-ffi

C interface for mikrio object storage.

The C header is [`include/mikrio.h`](include/mikrio.h). Platform archives
include the ABI-versioned library, linker alias or import library, and matching
SQLite companion.

Use `mikrio_v1_s3_store_open` for an existing AWS S3 bucket. Keep the
[cache and queued uploads](https://meltyshev.github.io/mikrio/api/#embedded-s3)
in a separate directory.

See the [project documentation](https://meltyshev.github.io/mikrio/) for
building, deployment, compatibility, and the required shared SQLite runtime.

Licensed under Apache-2.0.
