# dev

What exists to test, check and release archipel, not to use it. An app built on the library needs nothing in here; whoever changes the library does.

| Folder | What | Run |
|---|---|---|
| [`testdata/`](testdata) | Recorded sessions of every harness, and the state, rendering and daemon output each must produce. The Rust core, both SDKs and every kit are tested against them, and the daemon's `--fake` replays them | By the test suites (`AGENTS.md`, "Build and test") |
| [`conformance/`](conformance) | Live checks of the real harnesses, compared with a recorded baseline. Costs a few cents | `just conformance <agent>` |
| [`record/`](record) | Records new sessions of the real adapters into `testdata/` | `dev/record/README.md` |
| [`watch/`](watch) | Looks for new versions of the adapters, harnesses and ACP, and writes down what changed into `docs/updates/` | `just watch` |
| [`scripts/`](scripts) | `release.sh` and `release-build.sh` publish a release; `scrub-recordings.py` takes what is personal out of a recording before it is committed; `addon-coverage.sh` and `addon-mutations.py` say whether the addon system's tests are enough | From the repository's root |

Why things are the way they are is in [`docs/research/`](../docs/research), indexed in [`docs/README.md`](../docs/README.md).
