# Infra Tool Kit

Utility for managing Rust [simpleinfra](https://github.com/rust-lang/simpleinfra).

## Features

- Apply the current branch's changes to every affected Terraform/Terragrunt
  root module, logging into each AWS account and preserving the normal apply
  confirmation prompt. Fetches the default branch from `origin` before calculating
  changes, using the updated remote reference as the comparison base. Ignores
  Markdown documentation changes when selecting affected modules. Reinitializes
  modules whose backend configuration changed, without migrating state.
  Follows Terragrunt `include`s (e.g. the `source` inherited from `root.hcl`)
  and resolves `get_repo_root()`, `get_terragrunt_dir()` and
  `get_parent_terragrunt_dir()` in sources and dependency paths. Warns about
  includes and values it can't resolve, and lists the changed files that don't
  affect any root module. Ignores nested git checkouts, like worktrees inside
  the repository.
  Asks whether to continue with the remaining modules when a module's apply
  doesn't succeed, e.g. because you declined it or Terraform failed. Lists the
  modules whose apply didn't succeed at the end of the run, then exits with a
  non-zero status
- Run `plan` for every Terraform/Terragrunt root module affected by the current
  branch's changes, selecting the same modules as `apply` but never applying
  them or asking for confirmation. Prints a summary and the plan of each module
  with changes. Use `--clipboard` to copy the output
- Update Terragrunt states verifying that the changes don't edit the state
- Run `plan` for every lockfile of a PR
- Show the dependency graph of the modules

## Useful aliases

```bash
alias ill='eval "$(infratk legacy-login)"'
alias icd='eval "$(infratk cd)"'
```
