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

`codeowned` is a GitHub Action that checks whether a pull request has been approved by an owner of each changed file. The people in an `OWNERS` file can approve changes to any file in its folder and subfolders.

For example, a repository could have these three `OWNERS` files:

```text
# OWNERS
@dave

# src/billing/OWNERS
@alice
@bob

# src/search/OWNERS
@carol
```

A pull request that changes one of the files below then needs approval from one of the people next to it:

| Changed file             | Who can approve it    |
| ------------------------ | --------------------- |
| `src/billing/invoice.rs` | @alice, @bob or @dave |
| `src/search/index.rs`    | @carol or @dave       |
| `build.rs`               | @dave                 |

[Chromium](https://chromium.googlesource.com/chromium/src/+/HEAD/docs/code_reviews.md#owners-files), Android and Google's internal repository work this way, unlike GitHub's `CODEOWNERS`, where only the last matching line counts.

The action sets a commit status and updates a comment on the pull request:

> ### ⏳ 1 of 2 files still needs an owner's approval
>
> |     | Files                    | Direct owners | Approvers |
> | --- | ------------------------ | ------------- | --------- |
> | ⏳  | `src/search/index.rs`    | @carol        | None yet  |
> | ✅  | `src/billing/invoice.rs` | alice, bob    | alice     |

Reviews are requested from the direct owners, who are listed in the closest `OWNERS` file. If only an owner from a parent folder approves, the check still passes and the row shows 🟡.

## Setup

1. Install the CLI with `cargo install codeowned`, or download it from the [latest release](https://github.com/simonepri/codeowned/releases/latest).
2. Run `codeowned init` in your repository. It creates an `OWNERS` file, an [`owners.toml`](#ownerstoml) file with the settings, and two workflows, `owners.yml` and `owners-review.yml`. To convert existing rules, add `--from codeowners` or `--from codeowners-plus`; it then lists every file whose approvers would change.
3. Add at least one owner to `OWNERS`, run `codeowned lint`, and merge the files to your default branch.
4. Protect your default branch and require the `codeowned` status check. Leave GitHub's **Dismiss stale pull request approvals** setting off, because it drops every approval on any push or rebase.

Anyone who can merge changes to `owners.toml` or the workflows controls future checks, so give those files owners you trust.

<details>
<summary>Protect against people with write access, and use GitHub teams</summary>

The default setup protects against mistakes and outside contributors. Someone with write access could still add a workflow that posts a passing `codeowned` status. To prevent that, create a GitHub App with the permissions listed in `owners.yml`, pass its token to the action as `token`, and pin the required status check to that App.

`@org/team` owners also need such a token, with the organization permission `Members: read`.

</details>

<details>
<summary>Action inputs and outputs</summary>

| Input         | Default               | Description                                                                        |
| ------------- | --------------------- | ---------------------------------------------------------------------------------- |
| `pr`          |                       | Pull request to check, for example to recheck one by hand with `workflow_dispatch` |
| `token`       | `${{ github.token }}` | GitHub API token                                                                   |
| `status-name` | `codeowned`           | Name of the commit status                                                          |
| `post-status` | `true`                | Set to `false` when another workflow step posts the status                         |

The output `verdict` is `approved`, `waiting`, `skipped` or `error`. Only `approved` means that owners approved the pull request. The output `head-sha` is the commit that was checked. If you post the status yourself, post it to that commit.

</details>

<details>
<summary>Pre-commit hook</summary>

```yaml
repos:
  - repo: https://github.com/simonepri/codeowned
    rev: v0.1.0
    hooks:
      - id: codeowned-lint
```

</details>

## `OWNERS` files

An `OWNERS` file can be in any folder. Each line adds owners or changes who can approve:

| Line                           | Meaning                                                                            |
| ------------------------------ | ---------------------------------------------------------------------------------- |
| `@alice`, `@my-org/team`       | A person or team that can approve                                                  |
| `alice@example.com`, `alice@`  | The same by email, mapped to a GitHub handle in `owners.toml`                      |
| `*`                            | No approval needed                                                                 |
| `per-file *.md=@carol`         | Also an owner of the matching files, here and in subfolders                        |
| `set noparent`                 | Owners of parent folders can't approve                                             |
| `per-file *.sql=set noparent`  | The same for these files, and here only matching `per-file` lines count            |
| `file:/owners/DATABASE_OWNERS` | The owners listed in another file, named `OWNERS`, `X_OWNERS` or `OWNERS_X`        |
| `include /src/billing/OWNERS`  | Everything in another such file, including its `per-file` and `set noparent` lines |
| `# text`                       | A comment                                                                          |

Whoever can edit an imported file can change who approves in every folder that imports it.

To see who can approve a file, run `codeowned who`:

```console
$ codeowned who src/billing/invoice.rs
File: src/billing/invoice.rs
  @alice [direct] (src/billing/OWNERS:1)
  @bob [direct] (src/billing/OWNERS:2)
  @dave [parent] (OWNERS:1)
```

### Good practice

- **Keep the number of `OWNERS` files small.** Add one where a team, project or area has its own owners, not in every subfolder.
- **List people in the folder they look after**, at least two per folder. Owners in the top folder can approve everything.
- **Repeat a parent owner only if they also look after the subfolder.** It makes them a direct owner, who gets review requests.
- **Treat `set noparent` as an exception**, as [Chromium does](https://chromium.googlesource.com/chromium/src/+/HEAD/docs/code_reviews.md). Changes get stuck when the few remaining owners are away.

### When to use `set noparent`

Use it for files where an approval from the usual owners isn't enough, because only certain people can judge the risk:

```text
# src/OWNERS
# Migrations can lose data, so the database team has to review them.
per-file *.sql=set noparent
per-file *.sql=file:/owners/DATABASE_OWNERS
```

- Adding it needs approval from an owner of a parent folder, if there is one, because it takes away their say.
- At least two owners with write access have to remain. If they all leave, a repository admin has to merge the fix without the check.
- `OWNERS` files in subfolders can still add owners, and the folder's own owners can edit these lines. To prevent both, add the same two lines again with `OWNERS` in place of `*.sql`, and make sure that only the right people can edit `DATABASE_OWNERS`. Subfolders that already have an `OWNERS` file keep their say.

## How approvals work

- The rules come from the base branch, so a pull request can't change its own rules.
- Only owners with write access to the repository count.
- Authors approve the files they own by opening the pull request, unless someone else pushed to it or an owner requested changes.
- An approval covers the files that were in the pull request at that time. Files added later need a new one.
- An approval stays when a file changes later. If you set `reapprove_changed_files = true` in `owners.toml`, the file needs a new one, unless the change is still the same, for example after a rebase or when a stacked pull request moves to a new base branch.
- Moving a file needs approval from the owners of both folders.
- Draft pull requests get the commit status, but no comment or review requests.
- While a pull request has a merge conflict, GitHub doesn't run the check for new reviews. They count once the conflict is resolved.

## `owners.toml`

The `OWNERS` files say who can approve. `owners.toml`, in the top folder of the repository, holds the settings for how the check works. The file is optional, and so is each setting.

These are the defaults:

```toml
unowned = "allow"                # files without owners need no approval; "deny" blocks them
self_approval = true             # authors can approve files they own
request_reviews = "direct"       # "all" also asks parent owners, "none" asks nobody
reapprove_changed_files = false  # true: files that change after an approval need a new one
```

These are off until you add them:

```toml
branches = ["release/*"]           # also check pull requests into these branches
trusted_pushers = ["my-bot[bot]"]  # can push to a pull request without turning off self-approval
default_domain = "example.com"     # makes alice@ mean alice@example.com

[identities]
alice = "alice-gh"                 # the GitHub handle for alice@
"bob@example.org" = "bob-gh"       # other domains need the full email
```

Pull requests into the default branch are always checked. Other branches have to be listed in `branches` on the default branch and be protected, otherwise they are skipped.

## Using with coding agents

If you use coding agents (Codex, Claude Code, etc.), consider adding this to your `AGENTS.md`:

```markdown
#### Code ownership: OWNERS files

An `OWNERS` file lists who can approve changes to its folder and everything below it. Owners of parent folders can approve too.

- Add one where a team, project or area has its own owners, not in every subfolder.
- For someone who looks after only some files, use `per-file <glob>=@user`.
- `set noparent` stops parent owners from approving. It is an exception for files whose risk only certain people can judge, such as security boundaries, private data or database migrations. Wanting control or fewer review requests is not a reason. Explain the risk and ask before adding it, limit it to those files with `per-file`, and give the reason in a comment.
```

## Alternatives

|                                               | codeowned              | GitHub `CODEOWNERS` | Codeowners Plus   | Prow            |
| --------------------------------------------- | ---------------------- | ------------------- | ----------------- | --------------- |
| Runs on                                       | GitHub Actions         | GitHub              | GitHub Actions    | Your own server |
| Time until the result shows on a pull request | 🟡 10-15 s             | 🟢 Immediate        | 🟡 10-45 s        | 🟡 10-60 s      |
| Rules in each folder                          | ✅                     | ❌                  | ✅                | ✅              |
| Parent owners can approve too                 | ✅                     | ❌ Last match wins  | ❌ One rule wins  | ✅              |
| Shared lists of owners                        | ✅ Files, GitHub teams | 🟡 GitHub teams     | 🟡 GitHub teams   | ✅ Aliases file |
| Can require approval from two teams at once   | ❌ By design           | ❌                  | ✅                | ❌              |
| Authors can approve their own files           | ✅                     | ❌                  | ✅ Off by default | ✅              |
| Moving a file asks the old folder's owners    | ✅                     | ✅                  | ❌                | ❌              |

## License

[Apache 2.0](license). The `OWNERS` parser and matching rules are ported from Gerrit's [`code-owners` plugin](https://gerrit.googlesource.com/plugins/code-owners/). This project is not affiliated with Google.
