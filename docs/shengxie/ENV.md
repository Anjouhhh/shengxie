# Build environment (plan T0)

Pinned inputs for a reproducible build. Change them only in a dedicated PR and
record the CI run that proves the new value.

| Item                 | Value                                                                                                 | Source of truth                                                | Status                                                                                                                 |
| -------------------- | ----------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Upstream             | `cjpais/Handy@bd77b22ee33231114da09aff91b37810b9d0e955` (tag `v0.10.3`, local tag `upstream-v0.10.3`) | git                                                            | pinned                                                                                                                 |
| Rust                 | `1.100.1`                                                                                             | `rust-toolchain.toml`                                          | pinned; passed CI on `14239811` (see below)                                                                            |
| Bun                  | `1.4.5`                                                                                               | `.bun-version` (read by every workflow via `bun-version-file`) | pinned; CI on `14239811` installed `1.4.5+a7733435c`                                                                   |
| JS dependencies      | `bun.lock`                                                                                            | installed with `--frozen-lockfile` in CI                       | pinned                                                                                                                 |
| Rust dependencies    | `src-tauri/Cargo.lock`                                                                                | committed                                                      | pinned                                                                                                                 |
| Vulkan SDK (Windows) | `1.4.309.0`                                                                                           | `.github/workflows/build.yml`                                  | pinned                                                                                                                 |
| Linux CI runner      | `ubuntu-24.04` (`test.yml`), `ubuntu-latest` (`code-quality.yml`, `playwright.yml`)                   | workflows                                                      | `14239811` run: `ubuntu-24.04` image `20261129.29.1`; `ubuntu-latest` resolved to `ubuntu-26.04` image `20261129.15.1` |
| Windows CI runner    | `windows-latest`                                                                                      | `build.yml` (prints `ImageOS` / `ImageVersion`)                | `14239811` run: `windows-2025-vs2026` image `20261129.326.1`                                                           |

## First CI run (measured on `14239811`)

These are the measured values from the CI runs on PR #1 head
`14239811d399c5d0ee257335c0cb5ec2153752dd` (tree `b754bfd5172db47f0c1294bac9572c3ed6d7c7d6`),
2026-12-08. Any later SHA, including the commit that added this section, is
proven only by its own CI runs. All runs are on GitHub-hosted runners, not real
hardware.

- Upstream baseline `bd77b22e` (`main`, manual dispatch): `test.yml` https://github.com/Anjouhhh/shengxie/actions/runs/47979368166 success (357 passed, 0 failed, 20 ignored); code quality https://github.com/Anjouhhh/shengxie/actions/runs/47979372197 success; Playwright https://github.com/Anjouhhh/shengxie/actions/runs/47979375869 success (2 passed).
- `test.yml` run URL / result: https://github.com/Anjouhhh/shengxie/actions/runs/47985658883 success (361 passed, 0 failed, 20 ignored; the 4 extra are `shengxie_win` tests). Code quality https://github.com/Anjouhhh/shengxie/actions/runs/47985657510 and Playwright https://github.com/Anjouhhh/shengxie/actions/runs/47985657560 also succeeded.
- `build.yml` run URL / installer SHA-256: https://github.com/Anjouhhh/shengxie/actions/runs/47985657537 success; `Shengxie_0.1.0_x64-setup.exe` `8358c6e7af72a242c4161f3f66d42cd8b18005c6b1c21043ec78e5190067cf35`. Install smoke on the same file: `/S` exit 0, `--list-models --json` exit 0 with all 78 offered catalog models listed, `--self-test-window` exit 0 in 10 of 10 runs.
- `rustc --version` printed by the run: `rustc 1.100.1 (20ddd0171 2026-11-25)` (Windows build); `test.yml` installed `1.100.1` from `rust-toolchain.toml`.
- Runner image versions: Windows `windows-2025-vs2026` `20261129.326.1` (Windows Server 2025 10.0.26100); Linux `ubuntu-24.04` `20261129.29.1` (`test.yml`) and `ubuntu-26.04` `20261129.15.1` (`ubuntu-latest`, code quality and Playwright).

## Local development

The Linux build needs the WebKitGTK, GTK layer shell, ALSA and Vulkan dev
packages listed in `.github/workflows/test.yml`. Windows needs Visual Studio
Build Tools (C++), the Vulkan SDK and SPIRV-Headers as in `build.yml`.

### Environment flag compatibility

`SHENGXIE_NO_GTK_LAYER_SHELL` and `SHENGXIE_KEEP_VULKAN_IMPLICIT_LAYERS`
replace the `HANDY_` spellings of those two flags. An existing `HANDY_`
flag still works if its `SHENGXIE_` counterpart is unset. An explicit
false value on the new flag overrides a truthy legacy value. The explicit
`VK_LOADER_LAYERS_DISABLE` override continues to take precedence.
