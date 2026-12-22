# Contributing to Stratum

Bug reports, reproductions and small fixes are welcome. For a change to routing behaviour, the event format or an experiment, open an issue first so the approach is agreed before you write code.

## Set up

| Part | Needs | Run its checks from |
| --- | --- | --- |
| Gateway, router, event log | Rust stable | `crates` |
| Observer | Go 1.26 | `services/causal-observer` |
| Oracle, experiment code, load harness | [uv](https://docs.astral.sh/uv/) | `services/cache-oracle`, `services/experiment-engine`, `benchmarks/harness` |

On Windows, the [setup runbook](docs/runbooks/gateway-dev-setup.md) covers the C++ linker that Rust needs.

## Check your change

Run the commands for the parts you touched. CI runs all of them.

```sh
# crates
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features

# services/causal-observer
go vet ./... && go test ./...

# each Python project
uv sync --locked --dev
uv run --no-sync pytest -q
```

## What a pull request needs

- One purpose. Split unrelated fixes.
- A test that fails without the change, for any change in behaviour.
- Documentation updated in the same pull request when it describes what you changed.
- An entry in `docs/adr` when you pick one design over a real alternative.

## Performance and experiment claims

State the commit, machine, workload, sample size and error rate. Give an interval with each estimate, and keep runs that showed nothing. Do not compare results from different load generator versions. See the [benchmark method](benchmarks/README.md).

## Good first changes

- Add health and readiness routes to the gateway, and stop it gracefully.
- Restrict which addresses the oracle will accept in `POST /workers/register`.
- Test the storage format against a maintained replacement for `bincode`.
