---
name: commit-message
description: Writes a commit message from the staged changes. Use it when the user asks for a commit or for a commit message.
---

# Commit message

1. Run `git diff --staged`. If it is empty, say so and stop: do not stage files on your own.
2. Write a title in the imperative, 60 characters at most, that says what changes and not how.
3. If needed, add a body that explains why: one blank line after the title, lines of 72 characters.
4. Show the message to the user. Run `git commit` only if they asked for it.
