<p align="center">
  <a href="https://github.com/simonepri/codeowned">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg" />
      <img src="assets/logo-light.svg" alt="codeowned" width="380" />
    </picture>
  </a>
</p>
<p align="center">
  <strong>Google-style <code>OWNERS</code> files for GitHub pull requests.</strong>
  <br/>
  <sub>
    Open-source implementation of the <a href="https://chromium.googlesource.com/chromium/src/+/HEAD/docs/code_reviews.md#owners-files">OWNERS files</a> used by Google, Chromium and Android.
  </sub>
</p>
<p align="center">
  <a href="https://crates.io/crates/codeowned"><img src="https://img.shields.io/crates/v/codeowned.svg" alt="crates.io" /></a>
  <a href="license"><img src="https://img.shields.io/github/license/simonepri/codeowned.svg" alt="license" /></a>
</p>

## Why

GitHub's `CODEOWNERS` is one file for the whole repository, and only the last matching line counts. Give a team its own folder and everyone above it loses the right to approve there, unless you repeat their names on every line.

With `codeowned`, each folder can have an `OWNERS` file, and owners add up on the way down:

```text
OWNERS                  @dave
src/billing/OWNERS      @alice @bob
src/billing/invoice.rs  <- @alice, @bob or @dave can approve
src/search/OWNERS       @carol
src/search/index.rs     <- @carol or @dave can approve
```

It's the model that Google, Chromium and Android use, as a single GitHub Action with no server to run.

## What you see on a pull request

One comment that updates in place, and a commit status you can require before merging:

> ### ⏳ 1 of 3 files still need an owner's approval
>
> |     | Files                     | Direct owners | Approvers     |
> | --- | ------------------------- | ------------- | ------------- |
> | ⏳  | `src/search/index.rs`     | @carol        | None yet      |
> | 🟡  | `src/billing/invoice.rs`  | alice, bob    | dave (parent) |
> | ✅  | `src/billing/receipts.rs` | alice, bob    | alice         |

Only direct owners are asked to review. Parent owners can step in when they're away, and 🟡 shows where that happened.

## Get started

1. Install the command line tool:

   ```bash
   cargo install codeowned
   ```

   Or download a binary for Linux or macOS from the [latest release](https://github.com/simonepri/codeowned/releases/latest).

2. Create the `OWNERS` file, `owners.toml` and the GitHub workflows:

   ```bash
   codeowned init
   ```

   Already using something else? `codeowned init --from codeowners` and `--from codeowners-plus` convert your rules, and list every file where the people who can approve would change.

3. Add yourself to `OWNERS`, merge, then require the `codeowned` status on your main branch. See [GitHub Actions setup](docs/setup.md) for the details, including a hardened setup.

## `OWNERS` files

```text
# src/billing/OWNERS
@alice
@my-org/billing
file:/src/finance/OWNERS          # share another file's owners
per-file *.md=*                   # anyone can approve docs
per-file rates.toml=@bob          # bob can approve this file too
```

Add `set noparent` to stop inheriting from the folders above.

For files that only certain people may approve, whatever the `OWNERS` files say, add a restriction to `owners.toml`:

```toml
[[restricted]]
files = ["src/**/*.sql"]
owners = "/owners/DATABASE_OWNERS"
```

The full syntax and all settings are in [Format and configuration](docs/format.md).

## Made for real pull requests

- **Stacks and rebases:** an approval stays as long as the pull request still makes the same change, even when the one below it merges.
- **No silent mistakes:** an invalid line in an `OWNERS` file fails the check, instead of being skipped.
- **No self-service ownership:** rules come from the base branch, so a pull request can't make its author an owner.
- **Safe exits:** `set noparent` needs at least two owners, so one person leaving can't lock a folder.
- **Fast:** checking a pull request with 3,000 files takes about 20 ms, plus calls to GitHub.

## Commands

| Command                | What it does                                                    |
| ---------------------- | --------------------------------------------------------------- |
| `codeowned who <path>` | Shows who can approve a file, and which line says so (`--json`) |
| `codeowned lint`       | Finds mistakes in `OWNERS` files and `owners.toml`              |
| `codeowned init`       | Creates the starter files, or converts existing rules           |
| `codeowned check`      | Checks a pull request. This is what the GitHub Action runs      |

```console
$ codeowned who src/billing/invoice.rs
File: src/billing/invoice.rs
  @alice [direct] (src/billing/OWNERS:1)
  @bob [direct] (src/billing/OWNERS:2)
  @dave [parent] (OWNERS:1)
```

## How it compares

[Comparison with other tools](docs/compare.md) covers GitHub `CODEOWNERS`, Codeowners Plus, Gerrit `code-owners` and Prow.

## License

[Apache 2.0](license). The `OWNERS` parser and matching rules are ported from Gerrit's [`code-owners` plugin](https://gerrit.googlesource.com/plugins/code-owners/). Not affiliated with or endorsed by Google.
