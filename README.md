# babysit-app

A Mac and iOS app for watching and steering coding agents: every
[babysit](https://github.com/yusukeshib/babysit) session on every host.

Transparency comes first: the app shows everything the agents and their
tools send, so you can see all that happens. Nothing is dropped or hidden
because it looks redundant, internal or unknown; presentation may change
how something reads, never whether it can be seen. See
[Design](docs/design.md#principles).

babysit itself is generic (it runs and records any command); all
knowledge of pi and other agents lives in this app.

## Install

- Mac: download `babysit-app-<version>-arm64.dmg` from the
  [latest release](https://github.com/yusukeshib/babysit-app/releases/latest)
  and drag Babysit.app to Applications. It updates itself.
- iOS: TestFlight (invitation only).

## Build

```sh
scripts/patch-deps.sh   # once after cloning
cargo run --release -p babysit-app
```

## Docs

- [Design](docs/design.md)
- [Architecture](docs/architecture.md)
- [UI definition](docs/ui-definition.md)
- [Development](docs/development.md): tests, iOS builds, releases, updates, GPUI Kit
