# Comparison with Other Tools

Snapshot of documented behavior as of 2026-12-31.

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
| Author can approve own files        | Yes             | No                   | Optional           | Optional             | Optional    |
| Bad line in rules file              | Fails the check | Line skipped         | Line skipped       | Blocks submitting    | Not checked |
| Moving a file needs old path owners | Yes             | Not checked          | No                 | Yes                  | Not checked |
