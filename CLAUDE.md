@AGENTS.md

Read the relevant guides in [docs/agents/](docs/agents/) when working on CI,
releases, integrations, or Super Board.

## Claude Code setup

The `.claude/` installation is local and excluded from this repository.
With access to the private `micschr0/claude-configs` repository, install it with:

```bash
git clone git@github.com:micschr0/claude-configs.git ~/projects/claude-configs
ln -s ~/projects/claude-configs/gluco-hub-rs .claude
```

Edit shared and project-specific skills in that configuration repository. Sync
installed copies if the local installation uses a directory instead of a symlink.
Skills load on demand from their descriptions; keep skill instructions out of
this file.
