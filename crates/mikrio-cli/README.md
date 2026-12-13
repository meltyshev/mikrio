# mikrio-cli

Command-line interface for mikrio object storage.

The executable is `mikrio`. Install the platform archive from
[GitHub Releases](https://github.com/meltyshev/mikrio/releases) and keep its
matching SQLite companion. `cargo install` does not deploy that companion. Run
`mikrio --help` for commands.

Use the experimental
[test commands](https://meltyshev.github.io/mikrio/guides/testing-cli/) to run a
program against a disposable S3 endpoint.

See the [project documentation](https://meltyshev.github.io/mikrio/) for
building, deployment, compatibility, and the required shared SQLite runtime.

Licensed under Apache-2.0.
