# Build environment (plan T0)

Pinned inputs for a reproducible build. Change them only in a dedicated PR and
record the CI run that proves the new value.

| Item                 | Value                                                                                                 | Source of truth                                                | Status                                         |
| -------------------- | ----------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------------------- |
| Upstream             | `cjpais/Handy@bd77b22ee33231114da09aff91b37810b9d0e955` (tag `v0.10.3`, local tag `upstream-v0.10.3`) | git                                                            | pinned                                         |
| Rust                 | `1.100.1`                                                                                             | `rust-toolchain.toml`                                          | pinned; **not yet proven by a passing CI run** |
| Bun                  | `1.4.5`                                                                                               | `.bun-version` (read by every workflow via `bun-version-file`) | pinned; not yet proven by CI                   |
| JS dependencies      | `bun.lock`                                                                                            | installed with `--frozen-lockfile` in CI                       | pinned                                         |
| Rust dependencies    | `src-tauri/Cargo.lock`                                                                                | committed                                                      | pinned                                         |
| Vulkan SDK (Windows) | `1.4.309.0`                                                                                           | `.github/workflows/build.yml`                                  | pinned                                         |
| Linux CI runner      | `ubuntu-24.04` (`test.yml`), `ubuntu-latest` (`code-quality.yml`, `playwright.yml`)                   | workflows                                                      | image version: fill from first run log         |
| Windows CI runner    | `windows-latest`                                                                                      | `build.yml` (prints `ImageOS` / `ImageVersion`)                | image version: fill from first run log         |

## First CI run (to fill in)

- `test.yml` run URL / result:
- `build.yml` run URL / installer SHA-256:
- `rustc --version` printed by the run:
- Runner image versions:

## Local development

The Linux build needs the WebKitGTK, GTK layer shell, ALSA and Vulkan dev
packages listed in `.github/workflows/test.yml`. Windows needs Visual Studio
Build Tools (C++), the Vulkan SDK and SPIRV-Headers as in `build.yml`.
