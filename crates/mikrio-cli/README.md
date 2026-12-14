# mikrio-cli

Command-line interface for mikrio object storage.

The executable is `mikrio`. Install the platform archive from
[GitHub Releases](https://github.com/meltyshev/mikrio/releases) and keep its
matching SQLite companion. `cargo install` does not deploy that companion. Run
`mikrio --help` for commands.

Use [`mikrio s3`](https://meltyshev.github.io/mikrio/operations/#s3-connections)
to connect to an existing AWS S3 bucket. Pin objects for offline reads with
`mikrio cache pin` and send queued uploads with `mikrio delivery run`.

Use the experimental
[test commands](https://meltyshev.github.io/mikrio/guides/testing-cli/) to run a
program against a disposable S3 endpoint.

See the [project documentation](https://meltyshev.github.io/mikrio/) for
building, deployment, compatibility, and the required shared SQLite runtime.

Licensed under Apache-2.0.
