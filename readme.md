# codeowned

Google-style `OWNERS` files for GitHub pull requests.

Ownership adds up from the root directory down, rather than picking a single winning rule per file. Subdirectories inherit parent owners by default and can opt out with `set noparent`, share owner lists with `file:` and `include`, and enforce tamper-proof restrictions in `owners.toml`.

## Commands

| Command                | Purpose                                                                                                                                   |
| ---------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `codeowned check`      | Evaluate PR approvals, post commit status, update comment, and request reviews from direct owners                                         |
| `codeowned who <path>` | Show who can approve a file and which rule grants it (`--json` supported)                                                                 |
| `codeowned lint`       | Validate `owners.toml`, `OWNERS` syntax, imports, cycles, identities, and restrictions                                                    |
| `codeowned init`       | Create starter `owners.toml`, root `OWNERS`, and GitHub Actions workflows, or migrate with `--from codeowners` / `--from codeowners-plus` |

## Documentation

- [Format and configuration](docs/format.md)
- [GitHub Actions setup](docs/setup.md)
- [Comparison with other tools](docs/compare.md)

## Quick start

1. Run `codeowned init` in your repository.
2. Add GitHub handles (`@alice`), teams (`@my-org/team`), or emails to `OWNERS`.
3. Require the `codeowned` commit status on your protected branches.
