# Format and Configuration

## `OWNERS` files

An `OWNERS` file applies to the directory it sits in and all subdirectories beneath it, unless a child directory opts out with `set noparent`.

```text
# src/product/OWNERS
@alice
@my-org/backend
bob@
file:/src/design/OWNERS
per-file *.md=*
per-file BUILD=set noparent
per-file BUILD=@bob,@carol
```

### Supported lines

- **Comments and blank lines:** `#` starts a comment to the end of the line.
- **Users and teams:** `@handle`, `@org/team`, full emails (`alice@example.com`), short emails (`bob@` expanded with `default_domain`), and `*` (anyone; no review required).
- **File-level `set noparent`:** stops inheriting owners from parent directories for files in this directory and its subdirectories (including `OWNERS` files).
- **Global imports:**
  - `file:<path>`: imports global owners (and their transitive global owners) only. Ignores `per-file` rules and `set noparent` in the target file.
  - `include <path>`: imports global owners, `per-file` rules, and `set noparent`.
  - Imported files must be named `OWNERS`, `<PREFIX>_OWNERS`, or `OWNERS_<suffix>`. Paths starting with `/` are relative to the repository root; relative paths resolve against the importing file's directory and must not escape the repository with `..`.
  - **Import trust:** importing an `OWNERS` file delegates approval authority to whoever can approve changes to that target file. Keep imported files under `set noparent` or trusted folder owners so a less-privileged path cannot escalate permissions by editing the import target.
- **`per-file <globs>=<action>`:**
  - `<globs>` is a comma-separated list of Java NIO globs (`*` stops at `/`, `**` crosses `/`, `{a,b}`, `[...]`, `[!...]`, `\`). Spaces around commas are trimmed, and every glob is matched as `{**/,}<glob>` relative to the `OWNERS` file's directory. A leading `/` is rejected, and bare `*` patterns without `/` only match inside that directory (`**/foo` or `**/*.sql`).
  - `<action>` may be a comma-separated list of owners, `*`, `set noparent`, or `file:<path>`. `include` is not allowed in `per-file` rules.
  - Matching `per-file ...=set noparent` drops folder owners and parent directories for matching files, while sibling matching `per-file` rules still add.

One invalid line fails the entire `OWNERS` file with file name and line number. Every non-empty `OWNERS` file must contain at least one rule.

### `set noparent` safeguards

- Modifying or adding a `set noparent` rule fails if it leaves fewer than two people with write access to the repository (counting expanded teams and imports; `*` also passes).
- If a touched file sits under a `set noparent` rule that has since dropped below two owners with write access, the PR comment includes a warning.
- If a `set noparent` `OWNERS` file becomes stuck with zero active owners, root owners can recover it without admin bypass by temporarily adding a `[[restricted]]` entry for that `OWNERS` file in `owners.toml`, landing the fix, and then removing the `[[restricted]]` entry.

## `owners.toml`

`owners.toml` lives at the repository root. Unknown keys are errors.

```toml
default_domain = "example.com"      # expands bob@ to bob@example.com
unowned = "allow"                   # "allow" (default) or "deny"
self_approval = true                # author who owns a file satisfies it (default: true)
request_reviews = "direct"          # "direct" (default), "all", or "none"
trusted_pushers = ["my-bot[bot]"]   # bots that may push without disabling self-approval

[[restricted]]
files = ["src/product/**/*.sql"]    # root globs; **/ matches zero or more directories
owners = "/owners/DATABASE_OWNERS"  # OWNERS file naming the required owners

[identities]
bob = "bob-gh"                      # maps email local-part (under default_domain) or full email
```

Any email owner ref that cannot be mapped to a GitHub handle via `[identities]` is rejected by `codeowned lint` and `codeowned check`.

### Restrictions

When a file matches a `[[restricted]]` entry in `owners.toml`, normal `OWNERS` inheritance and `per-file` rules are ignored for that file; only the listed restricted owners count as direct owners. Overlapping `[[restricted]]` entries that match the same file are rejected rather than letting one silently win.

Make sure the directory holding each `owners` target (such as `/owners/` in the example above) is itself tightly owned. Whoever can edit the `owners` target file controls who can approve restricted paths.

Unlike `OWNERS` globs (which follow Gerrit's Java NIO behavior), `[[restricted]]` `files` patterns treat `**/` as zero or more directories so `src/product/**/*.sql` also protects `src/product/a.sql`, while bare patterns like `"*.sql"` (without `/` and not `"**"`) are rejected because they only match in the repository root.

### Adoption defaults

When `owners.toml` or the root `OWNERS` file does not yet exist on the base branch, `codeowned` falls back to defaults (`unowned = "allow"`, `self_approval = true`, `request_reviews = "direct"`). Any file covered by an `OWNERS` file still requires its owners (including when all listed owners lost write access), while uncovered files pass unless `unowned = "deny"` is set.
