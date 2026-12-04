//! The Terragrunt units of the repository, as Terragrunt itself evaluates them.

use std::{
    collections::{BTreeSet, HashSet},
    iter,
};

use camino::{Utf8Path, Utf8PathBuf};
use semver::Version;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::{cmd::Cmd, dir};

/// First Terragrunt version whose `find --reading` lists the files of the
/// units' local module sources, including the relative ones inherited through
/// an `include`. Older versions omit them without failing.
const MIN_VERSION: Version = Version::new(1, 2, 0);

/// A Terragrunt unit, as listed by `terragrunt find`.
#[derive(Debug, Deserialize)]
pub struct Unit {
    /// Directory of the unit.
    pub path: Utf8PathBuf,
    /// Directories of the units it depends on, from its `dependency` and
    /// `dependencies` blocks.
    #[serde(default)]
    pub dependencies: Vec<Utf8PathBuf>,
    /// Files it reads, e.g. the files it includes, the ones it reads with
    /// functions like `file()` and the files of its local module source.
    #[serde(default)]
    pub reading: Vec<Utf8PathBuf>,
}

impl Unit {
    /// The directories the unit depends on: the units it depends on, and the
    /// top-most directories of the Terraform files it reads, i.e. its local
    /// module source.
    pub fn depends_on(&self) -> Vec<Utf8PathBuf> {
        let tf_dirs = self
            .reading
            .iter()
            .filter(|file| file.extension() == Some("tf"))
            .filter_map(|file| file.parent())
            .collect::<BTreeSet<_>>();
        let module_dirs = tf_dirs
            .iter()
            // Terragrunt lists the files of the module source recursively. The
            // module uses its nested modules through its own `source`
            // attributes, and doesn't use the others, like examples.
            .filter(|dir| {
                !dir.ancestors()
                    .skip(1)
                    .any(|ancestor| tf_dirs.contains(ancestor))
            })
            // A unit isn't a dependency of itself.
            .filter(|dir| **dir != self.path)
            .map(|dir| dir.to_path_buf());
        let mut dependencies = self
            .dependencies
            .iter()
            .cloned()
            .chain(module_dirs)
            .collect::<Vec<_>>();
        // A unit can use the directory of a unit it depends on as its module
        // source.
        dependencies.sort();
        dependencies.dedup();
        dependencies
    }
}

/// List the Terragrunt units in `unit_dirs`, relative to the current
/// directory, with paths relative to it. Panics if Terragrunt skips one.
pub fn find_units(unit_dirs: &BTreeSet<Utf8PathBuf>) -> Vec<Unit> {
    // Without filters, `terragrunt find` would list every unit.
    if unit_dirs.is_empty() {
        return vec![];
    }
    check_version();
    let args = find_args(&dir::current_dir(), unit_dirs);
    debug!("Running terragrunt {}", args.join(" "));
    let output = Cmd::new("terragrunt", &args)
        .hide_command()
        .hide_stdout()
        .run();
    // Terragrunt printed why on stderr.
    assert!(output.status().success(), "terragrunt find failed");
    select_units(parse_units(output.stdout()), unit_dirs)
}

/// The arguments of `terragrunt find` listing the units in `unit_dirs`,
/// relative to `working_dir`.
fn find_args(working_dir: &Utf8Path, unit_dirs: &BTreeSet<Utf8PathBuf>) -> Vec<String> {
    // Terragrunt takes its working directory from `$PWD` when that's a symlink
    // to the current directory, and then lists no units. Passing the resolved
    // current directory also overrides `TG_WORKING_DIR`.
    let working_dir = format!("--working-dir={working_dir}");
    // Evaluating a unit runs its `run_cmd`s, so only let Terragrunt evaluate
    // the given units, and not e.g. the ones of nested git checkouts. Ignore
    // the `.terragrunt-filters` file, whose filters would add other units.
    [
        "find",
        "--json",
        "--dependencies",
        "--reading",
        "--no-filters-file",
        &working_dir,
    ]
    .into_iter()
    .map(String::from)
    .chain(unit_dirs.iter().map(|dir| format!("--filter=./{dir}")))
    .collect()
}

fn parse_units(json: &str) -> Vec<Unit> {
    let mut units: Vec<Unit> =
        serde_json::from_str(json).expect("failed to parse the output of terragrunt find");
    for unit in &mut units {
        for dir in iter::once(&mut unit.path).chain(&mut unit.dependencies) {
            // Terragrunt calls the current directory `.`, but infratk strips
            // the current directory from paths, which leaves ``.
            if dir == "." {
                *dir = Utf8PathBuf::new();
            }
        }
    }
    units
}

/// Keep the `units` in `unit_dirs`, failing if one is missing.
fn select_units(units: Vec<Unit>, unit_dirs: &BTreeSet<Utf8PathBuf>) -> Vec<Unit> {
    // `terragrunt find` doesn't fail when it skips units, e.g. the ones in a
    // dependency cycle, but infratk would miss the modules they affect.
    let listed_units = units.iter().map(|unit| &unit.path).collect::<HashSet<_>>();
    let missing_units = unit_dirs
        .iter()
        .filter(|dir| !listed_units.contains(dir))
        .collect::<Vec<_>>();
    assert!(
        missing_units.is_empty(),
        "terragrunt find didn't list the Terragrunt units {missing_units:?}: see its warnings \
         above, e.g. about a dependency cycle, and Terragrunt's environment variables, like \
         TG_QUEUE_CONSTRUCT_AS"
    );
    units
        .into_iter()
        // In case `terragrunt find` lists other units, e.g. the ones of nested
        // git checkouts: infratk must never apply them.
        .filter(|unit| unit_dirs.contains(&unit.path))
        .collect()
}

fn check_version() {
    let output = Cmd::new("terragrunt", ["--version"])
        .hide_command()
        .hide_stdout()
        .run();
    // Terragrunt printed why on stderr.
    assert!(output.status().success(), "terragrunt --version failed");
    let requirement = format!(
        "infratk needs Terragrunt {MIN_VERSION} or newer to find the modules used by Terragrunt \
         units"
    );
    let Some(version) = parse_version(output.stdout()) else {
        // E.g. source builds report version `latest`.
        warn!(
            "Can't parse the Terragrunt version from {:?}: {requirement}",
            output.stdout()
        );
        return;
    };
    assert!(version >= MIN_VERSION, "{requirement}, but found {version}");
}

/// Parse the output of `terragrunt --version`, like `terragrunt version v1.2.4`.
fn parse_version(output: &str) -> Option<Version> {
    let version = output.split_whitespace().last()?;
    Version::parse(version.trim_start_matches('v')).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_depends_on_its_dependencies_and_module_source() {
        // Trimmed from the output of `terragrunt find --json --dependencies
        // --reading` in simpleinfra, plus a nested `examples` directory and a
        // Terraform file in the unit's own directory.
        let units = parse_units(
            r#"[
  {
    "type": "unit",
    "path": "terragrunt/accounts/dev-desktops-prod/westeurope",
    "dependencies": [
      "terragrunt/accounts/dev-desktops-prod/resource-group"
    ],
    "reading": [
      "terragrunt/accounts/dev-desktops-prod/account.json",
      "terragrunt/accounts/dev-desktops-prod/azure-provider.hcl",
      "terragrunt/accounts/dev-desktops-prod/westeurope/extra.tf",
      "terragrunt/modules/dev-desktops-azure/_terraform.tf",
      "terragrunt/modules/dev-desktops-azure/firewall.tf",
      "terragrunt/modules/dev-desktops-azure/examples/main.tf",
      "terragrunt/root.hcl"
    ]
  },
  {
    "type": "unit",
    "path": "terragrunt/accounts/dev-desktops-prod/resource-group"
  }
]"#,
        );

        // The included `.hcl` files and the files read with `file()` aren't
        // modules: infratk selects the units affected by them by their
        // location instead. `extra.tf` would be read if the unit used its own
        // directory as module source, but a unit doesn't depend on itself.
        // Terragrunt lists the files of the module source recursively, but the
        // nested `examples` directory isn't a dependency: the module uses its
        // nested modules through its own `source` attributes, which infratk
        // reads from the module's files, and doesn't use the others.
        assert_eq!(
            units[0].depends_on(),
            vec![
                Utf8PathBuf::from("terragrunt/accounts/dev-desktops-prod/resource-group"),
                Utf8PathBuf::from("terragrunt/modules/dev-desktops-azure"),
            ]
        );
        // Terragrunt omits the empty lists.
        assert!(units[1].depends_on().is_empty());
    }

    #[test]
    fn current_directory_is_named_like_infratk_does() {
        // Trimmed from the output of `terragrunt find --json --dependencies` in
        // a unit's directory, with a unit nested in it.
        let units = parse_units(
            r#"[
  {
    "type": "unit",
    "path": "."
  },
  {
    "type": "unit",
    "path": "child",
    "dependencies": [
      "."
    ]
  }
]"#,
        );

        // infratk strips the current directory from paths, which leaves ``.
        // With Terragrunt's `.`, infratk wouldn't match the unit in the
        // current directory with the one it found, and would drop its
        // dependencies.
        assert_eq!(units[0].path, Utf8PathBuf::new());
        assert_eq!(units[1].dependencies, vec![Utf8PathBuf::new()]);
    }

    #[test]
    fn find_only_evaluates_the_given_units() {
        let unit_dirs = BTreeSet::from([
            Utf8PathBuf::new(),
            Utf8PathBuf::from("terragrunt/accounts/root/wiz"),
        ]);

        let args = find_args(Utf8Path::new("/repo"), &unit_dirs);

        assert_eq!(
            args,
            [
                "find",
                // infratk parses the JSON output. `--dependencies` and
                // `--reading` list the units and the module sources each unit
                // depends on: the edges of infratk's graph.
                "--json",
                "--dependencies",
                "--reading",
                // The filters of a `.terragrunt-filters` file would add other
                // units.
                "--no-filters-file",
                // Terragrunt lists no units if `$PWD` is a symlink to the
                // current directory, and `TG_WORKING_DIR` could point it to
                // another checkout.
                "--working-dir=/repo",
                // Evaluating a unit runs its `run_cmd`s, and without filters
                // `terragrunt find` evaluates every unit below the working
                // directory, e.g. the ones of nested git checkouts. infratk
                // calls the current directory ``, so its unit must still get a
                // filter of its own.
                "--filter=./",
                "--filter=./terragrunt/accounts/root/wiz",
            ]
        );
    }

    #[test]
    #[should_panic(expected = "terragrunt find didn't list the Terragrunt units")]
    fn units_missing_from_terragrunt_find_fail() {
        let unit_dirs =
            BTreeSet::from([Utf8PathBuf::from("terragrunt/accounts/production/runtime")]);

        // `terragrunt find` skips units without failing, e.g. the ones in a
        // dependency cycle, so infratk would silently miss the modules
        // affected by changes to them.
        select_units(vec![], &unit_dirs);
    }

    #[test]
    fn units_of_nested_git_checkouts_are_dropped() {
        let state = "terragrunt/accounts/legacy/crates-io-prod/crates-io";
        let units = parse_units(
            r#"[
  {
    "type": "unit",
    "path": "terragrunt/accounts/legacy/crates-io-prod/crates-io"
  },
  {
    "type": "unit",
    "path": "worktrees/agent/terragrunt/accounts/legacy/crates-io-prod/crates-io"
  }
]"#,
        );

        // infratk only asks `terragrunt find` for the units it found, and it
        // skips nested git checkouts, like a worktree created by a coding
        // agent. Even if Terragrunt listed a nested unit, infratk must not
        // apply it.
        let units = select_units(units, &BTreeSet::from([Utf8PathBuf::from(state)]));
        assert_eq!(
            units.iter().map(|unit| &unit.path).collect::<Vec<_>>(),
            [state]
        );
    }

    #[test]
    fn version_with_v_prefix_is_parsed() {
        assert_eq!(
            parse_version("terragrunt version v1.2.4\n"),
            Some(Version::new(1, 2, 4))
        );
    }

    #[test]
    fn version_without_v_prefix_is_parsed() {
        assert_eq!(
            parse_version("terragrunt version 1.2.4\n"),
            Some(Version::new(1, 2, 4))
        );
    }

    #[test]
    fn version_of_source_build_is_unknown() {
        // Terragrunt built from source reports version `latest`: infratk
        // can't check it, so it skips the check instead of failing.
        assert_eq!(parse_version("terragrunt version latest\n"), None);
    }
}
