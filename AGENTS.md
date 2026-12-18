# Repository Guidelines

Check the root `CLAUDE.md` file for repo defaults.
Consult crate-specific `CLAUDE.md` or `AGENTS.md` files when changing files in those crates.

## Messages on pull requests

An agent that posts a message on a pull request must start the message with the robot emoji (🤖)
and a space. The rule covers top-level comments, review bodies, inline review comments, and
replies in review threads, including edits of an earlier message. It applies to every tool that
posts the message, such as `gh pr comment`, `gh pr review`, or the GitHub API, and to every
account the agent posts from, including a human's account. The prefix tells readers that an agent
wrote the message and not a human.

If a skill requires a hidden marker line at the start of the message, such as
`<!-- review-approver -->`, keep the marker first and start the first visible line with the
emoji. The rule does not cover PR titles, PR descriptions, or commit messages.

The root `CLAUDE.md` states the same rule. Keep the two copies in sync.
