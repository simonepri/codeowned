<p align="center">
  <a href="https://github.com/simonepri/codeowned">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg" />
      <img src="assets/logo-light.svg" alt="codeowned" width="320" />
    </picture>
  </a>
</p>
<p align="center">
  <strong>Google-style <code>OWNERS</code> files for GitHub pull requests.</strong>
</p>
<p align="center">
  <a href="https://crates.io/crates/codeowned"><img src="https://img.shields.io/crates/v/codeowned.svg" alt="crates.io" /></a>
  <a href="license"><img src="https://img.shields.io/github/license/simonepri/codeowned.svg" alt="license" /></a>
</p>

`codeowned` is a GitHub Action that checks whether a pull request has been approved by the owners of the files it changes. Owners are listed in `OWNERS` files, which can be placed in any folder:

```text
OWNERS                  @dave
src/billing/OWNERS      @alice @bob
src/billing/invoice.rs  <- @alice, @bob or @dave can approve
src/search/OWNERS       @carol
src/search/index.rs     <- @carol or @dave can approve
```

An `OWNERS` file applies to its folder and everything below it, in addition to the `OWNERS` files of the folders above. This is how [Chromium](https://chromium.googlesource.com/chromium/src/+/HEAD/docs/code_reviews.md#owners-files), Android and Google's internal repository work. In GitHub's `CODEOWNERS`, only the last matching line counts, so the owners of a parent folder have to be repeated on every line below it.

The action sets a commit status and posts a comment on the pull request:

> ### ⏳ 1 of 3 files still need an owner's approval
>
> |     | Files                     | Direct owners | Approvers     |
> | --- | ------------------------- | ------------- | ------------- |
> | ⏳  | `src/search/index.rs`     | @carol        | None yet      |
> | 🟡  | `src/billing/invoice.rs`  | alice, bob    | dave (parent) |
> | ✅  | `src/billing/receipts.rs` | alice, bob    | alice         |

Reviews are requested from the direct owners, which are the ones in the closest `OWNERS` file. 🟡 means that only an owner from a parent folder has approved.

## Setup

Install the CLI with Cargo, or download a binary for Linux or macOS from the [latest release](https://github.com/simonepri/codeowned/releases/latest):

```bash
cargo install codeowned
```

Then run this in your repository:

```bash
codeowned init
```

It creates an `OWNERS` file, `owners.toml` and two GitHub workflows. Add at least one owner to `OWNERS` and merge the files. To block merging without approval, make the `codeowned` status required on your main branch. [GitHub Actions setup](docs/setup.md) explains the permissions and the action's inputs.

To convert existing rules, use `codeowned init --from codeowners` or `codeowned init --from codeowners-plus`. It lists the files where the set of people who can approve would change.

## `OWNERS` files

```text
# src/billing/OWNERS
@alice
@my-org/billing
file:/src/finance/OWNERS          # also the owners listed in this file
per-file *.md=*                   # anyone can approve Markdown files
per-file rates.toml=@bob          # @bob can also approve this file
```

`set noparent` stops a folder from inheriting the owners of the folders above it. It requires at least two owners, so that the folder isn't stuck when one of them leaves.

To limit who can approve certain files regardless of the `OWNERS` files, add them to `owners.toml`:

```toml
[[restricted]]
files = ["src/**/*.sql"]
owners = "/owners/DATABASE_OWNERS"
```

See [Format and configuration](docs/format.md) for the full syntax and all settings.

## How approvals work

- The `OWNERS` files are read from the base branch, so changes to them only apply after they are merged.
- Authors can approve their own changes to files they own, unless someone else pushed to the branch. Set `self_approval = false` to turn this off.
- An approval covers the files that were in the pull request when it was given, not files added later.
- If the pull request later changes an approved file in a different way, restricted files need a new approval and other files don't. Set `reapprove_changed_files` to `"all"` or `"none"` to change this. A rebase, or merging a lower pull request in a stack, doesn't count as a different change.
- An invalid line in an `OWNERS` file fails the check.

## Commands

| Command                | Description                                                            |
| ---------------------- | ---------------------------------------------------------------------- |
| `codeowned who <path>` | Show who can approve a file and where that is defined                  |
| `codeowned lint`       | Validate the `OWNERS` files and `owners.toml`                          |
| `codeowned init`       | Create the initial files, or convert them from another tool            |
| `codeowned check`      | Check a pull request and report the result. Used by the GitHub Action. |

```console
$ codeowned who src/billing/invoice.rs
File: src/billing/invoice.rs
  @alice [direct] (src/billing/OWNERS:1)
  @bob [direct] (src/billing/OWNERS:2)
  @dave [parent] (OWNERS:1)
```

## Alternatives

| Feature                             | codeowned       | GitHub `CODEOWNERS`  | Codeowners Plus    | Gerrit `code-owners` | Prow        |
| ----------------------------------- | --------------- | -------------------- | ------------------ | -------------------- | ----------- |
| Works on GitHub                     | Yes             | Yes                  | Yes                | No                   | Yes         |
| Needs a server                      | No              | No                   | No                 | Gerrit               | Prow        |
| Rules live in each folder           | Yes             | No                   | Yes                | Yes                  | Yes         |
| Parent owners can approve too       | Yes             | No (last match wins) | No (one rule wins) | Yes                  | Yes         |
| Folder can opt out of parents       | Yes             | n/a                  | n/a                | Yes                  | Yes         |
| Rules for single files or patterns  | Yes             | Yes                  | Yes                | Yes                  | Yes         |
| Share a list of owners              | Import a file   | Teams                | Teams              | Import a file        | Aliases     |
| GitHub teams                        | Yes             | Yes                  | Yes                | n/a                  | No          |
| Require approval from two groups    | No              | No                   | Yes (`&`)          | No                   | No          |
| Author can approve own files        | On by default   | No                   | Optional           | Optional             | Optional    |
| Bad line in rules file              | Fails the check | Line skipped         | Line skipped       | Blocks submitting    | Not checked |
| Moving a file needs old path owners | Yes             | Not checked          | No                 | Yes                  | Not checked |

Based on each tool's documentation as of December 2026.

## License

[Apache 2.0](license). The `OWNERS` parser and matching rules are ported from Gerrit's [`code-owners` plugin](https://gerrit.googlesource.com/plugins/code-owners/). This project is not affiliated with Google.
