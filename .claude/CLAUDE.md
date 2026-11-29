# CLAUDE.md

The repository's instructions for every coding agent are in `AGENTS.md`:

@../AGENTS.md

## Claude Code only

Prefer the built-in tools to their shell equivalents where one fits: `Read` over `cat`, `head`,
`tail` and `sed -n`; `Grep` over `rg` and `grep`; `Glob` over `find` and `ls -R`; `Edit` and
`Write` over `sed -i` and shell redirection. They are faster to approve and show up as file
links. This is a preference: use the shell when it does the job better, for example a pipeline,
a mechanical change across many files, or output a built-in tool cannot produce.

## Shell search

When a search has to run in the shell, use `rg`, never `grep`: it is faster and skips what
`.gitignore` lists, such as `target/`. The `Grep` tool, built on ripgrep, stays the first choice.
