# Infra Tool Kit

Utility for managing Rust [simpleinfra](https://github.com/rust-lang/simpleinfra).

## Features

- Apply the current branch's changes to every affected Terraform/Terragrunt
  root module, logging into each AWS account and preserving the normal apply
  confirmation prompt. Fetches the default branch from `origin` before calculating
  changes, using the updated remote reference as the comparison base. Ignores
  Markdown documentation changes when selecting affected modules. Reinitializes
  modules whose backend configuration changed, without migrating state.
  Asks Terragrunt (`terragrunt find`) for the units each Terragrunt unit
  depends on and for the files it reads, like its module (e.g. the `source`
  inherited from `root.hcl`), so includes, `dependency` and `dependencies`
  blocks and functions are evaluated like Terragrunt does. Warns about units
  whose module it can't find, and lists the changed files that don't affect any
  root module. Ignores nested git checkouts, like worktrees inside the
  repository.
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

## Requirements

The `apply`, `plan`, `graph` and `upgrade --git` commands need Terragrunt 1.2.0
or newer on `PATH`, to find the modules of Terragrunt units. Terragrunt
evaluates the units to find their dependencies, so their `run_cmd`s run
whenever infratk builds the module graph, e.g. simpleinfra's
`aws sts get-caller-identity` for each unit.

## Useful aliases

```bash
alias ill='eval "$(infratk legacy-login)"'
alias icd='eval "$(infratk cd)"'
```
