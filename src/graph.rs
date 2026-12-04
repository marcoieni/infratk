use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use camino::{Utf8Path, Utf8PathBuf};
use tracing::{debug, warn};

use petgraph::{graph::NodeIndex, Direction, Graph};

use crate::{
    dir,
    terragrunt::{self, Unit},
    LOCKFILE,
};

/// File name of a Terragrunt unit's configuration.
const TERRAGRUNT_UNIT_FILE: &str = "terragrunt.hcl";

/// A graph of terragrunt and terraform modules.
pub struct ModulesGraph {
    pub graph: Graph<Utf8PathBuf, i32>,
}

impl ModulesGraph {
    pub fn new(outdated_packages: Option<&BTreeSet<Utf8PathBuf>>) -> Self {
        let files = get_all_tf_and_hcl_files(&dir::current_dir());
        let units = terragrunt::find_units(&get_unit_dirs(&files));
        Self::from_files(&files, units, outdated_packages)
    }

    /// Build the graph from the Terraform and Terragrunt `files` in the
    /// current directory and their Terragrunt `units`.
    fn from_files(
        files: &[Utf8PathBuf],
        units: Vec<Unit>,
        outdated_packages: Option<&BTreeSet<Utf8PathBuf>>,
    ) -> Self {
        let tf_dirs = files
            .iter()
            .filter(|file| file.extension() == Some("tf"))
            .map(dir::get_stripped_parent)
            .collect::<HashSet<_>>();
        let unit_dependencies = units.into_iter().map(|unit| {
            // infratk can't tell which module a unit uses if it reads no
            // `.tf` file and has none in its directory, e.g. if Terragrunt
            // can't resolve its include, which doesn't make `terragrunt
            // find` fail, or if its module is remote.
            let reads_tf_file = unit
                .reading
                .iter()
                .any(|file| file.extension() == Some("tf"));
            if !reads_tf_file && !tf_dirs.contains(&unit.path) {
                warn!("Can't find the module of the Terragrunt unit {}", unit.path);
            }
            let dependencies = unit.depends_on();
            (unit.path, dependencies)
        });
        let file_dependencies = files
            .iter()
            .map(|file| (dir::get_stripped_parent(file), get_dependencies(file)));

        let mut graph: Graph<Utf8PathBuf, i32> = Graph::new();
        // Collection of `file` - `graph index`.
        let mut indices = HashMap::<Utf8PathBuf, NodeIndex>::new();
        for (module, dependencies) in file_dependencies.chain(unit_dependencies) {
            let node_index = indices
                .get(&module)
                .cloned()
                .unwrap_or_else(|| add_node(&mut graph, module, &mut indices, outdated_packages));
            for d in dependencies {
                let d_index = indices
                    .get(&d)
                    .cloned()
                    .unwrap_or_else(|| add_node(&mut graph, d, &mut indices, outdated_packages));

                graph.update_edge(node_index, d_index, 0);
            }
        }
        Self { graph }
    }

    pub fn get_dependent_modules_containing_lockfile<T>(&self, modules: &[T]) -> Vec<Utf8PathBuf>
    where
        T: AsRef<Utf8Path>,
    {
        self.get_dependent_modules(modules)
            .iter()
            .filter(|m| m.join(LOCKFILE).exists())
            .cloned()
            .collect()
    }

    /// Find deployable root modules affected by a set of changed files.
    ///
    /// A change to a reusable module also selects every root module depending
    /// on it. Account-level Terragrunt configuration selects all roots in that
    /// account, while repository-level Terragrunt configuration selects roots
    /// in every account. Markdown documentation changes are ignored.
    ///
    /// Use [`Self::get_files_without_root_module`] to tell the user which
    /// changed files this doesn't cover.
    pub fn get_affected_modules_containing_lockfile<T>(
        &self,
        changed_files: &[T],
    ) -> Vec<Utf8PathBuf>
    where
        T: AsRef<Utf8Path>,
    {
        self.get_affected_modules(changed_files)
            .into_iter()
            .filter(|module| module.join(LOCKFILE).exists())
            .collect()
    }

    /// Changed files, except documentation, that don't affect any root module
    /// (directory with a lockfile), e.g. because they aren't in a module or no
    /// root module depends on their module.
    pub fn get_files_without_root_module<'a, T>(&self, changed_files: &'a [T]) -> Vec<&'a Utf8Path>
    where
        T: AsRef<Utf8Path>,
    {
        changed_files
            .iter()
            .map(AsRef::as_ref)
            .filter(|file| {
                !is_documentation(file)
                    && self
                        .get_affected_modules_containing_lockfile(&[file])
                        .is_empty()
            })
            .collect()
    }

    fn get_affected_modules<T>(&self, changed_files: &[T]) -> Vec<Utf8PathBuf>
    where
        T: AsRef<Utf8Path>,
    {
        let modules = self.graph.node_weights().cloned().collect::<BTreeSet<_>>();
        let mut directly_changed = BTreeSet::new();

        for file in changed_files {
            let file = file.as_ref();
            // Documentation must not trigger global, account, or module selection.
            if is_documentation(file) {
                continue;
            }
            if is_global_terragrunt_file(file) {
                directly_changed.extend(
                    modules
                        .iter()
                        .filter(|module| module.starts_with("terragrunt/accounts"))
                        .cloned(),
                );
                continue;
            }

            if let Some(account) = account_for_account_level_file(file) {
                let account_dir = Utf8Path::new("terragrunt/accounts").join(account);
                directly_changed.extend(
                    modules
                        .iter()
                        .filter(|module| module.starts_with(&account_dir))
                        .cloned(),
                );
                continue;
            }

            let closest_module = modules
                .iter()
                .filter(|module| file.starts_with(module))
                .max_by_key(|module| module.components().count());
            if let Some(module) = closest_module {
                directly_changed.insert(module.clone());
            }
        }

        let directly_changed = directly_changed.into_iter().collect::<Vec<_>>();
        let affected = self.get_dependent_modules(&directly_changed);
        self.order_modules_prerequisites_first(&affected)
    }

    /// Order modules so every selected dependency precedes its dependents.
    fn order_modules_prerequisites_first(&self, modules: &[Utf8PathBuf]) -> Vec<Utf8PathBuf> {
        let indices = self.module_indices();
        let mut roots = modules
            .iter()
            .map(|module| indices[module.as_path()])
            .collect::<Vec<_>>();
        roots.sort_by(|left, right| self.graph[*left].cmp(&self.graph[*right]));
        let selected = roots.iter().copied().collect::<HashSet<_>>();
        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        let mut ordered = Vec::with_capacity(selected.len());

        for index in roots {
            self.visit_dependencies_first(
                index,
                &selected,
                &mut visiting,
                &mut visited,
                &mut ordered,
            );
        }

        ordered
    }

    fn visit_dependencies_first(
        &self,
        index: NodeIndex,
        selected: &HashSet<NodeIndex>,
        visiting: &mut HashSet<NodeIndex>,
        visited: &mut HashSet<NodeIndex>,
        ordered: &mut Vec<Utf8PathBuf>,
    ) {
        if visited.contains(&index) {
            return;
        }
        assert!(
            visiting.insert(index),
            "dependency cycle detected at {}",
            self.graph[index]
        );

        let mut dependencies = self
            .graph
            .neighbors_directed(index, Direction::Outgoing)
            .filter(|dependency| selected.contains(dependency))
            .collect::<Vec<_>>();
        dependencies.sort_by(|left, right| self.graph[*left].cmp(&self.graph[*right]));
        for dependency in dependencies {
            self.visit_dependencies_first(dependency, selected, visiting, visited, ordered);
        }

        visiting.remove(&index);
        visited.insert(index);
        ordered.push(self.graph[index].clone());
    }

    pub fn get_dependent_modules<T>(&self, modules: &[T]) -> Vec<Utf8PathBuf>
    where
        T: AsRef<Utf8Path>,
    {
        let indices = self.module_indices();
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();

        for module in modules {
            let module = module.as_ref();
            let index = *indices
                .get(module)
                .unwrap_or_else(|| panic!("module not found in graph: {module}"));
            if visited.insert(index) {
                queue.push_back(index);
            }
        }

        let mut dependent_modules = Vec::new();
        while let Some(index) = queue.pop_front() {
            debug!("Found dependent module: {:?}", self.graph[index]);
            dependent_modules.push(self.graph[index].clone());

            let mut dependents = self
                .graph
                .neighbors_directed(index, Direction::Incoming)
                .collect::<Vec<_>>();
            dependents.sort_by(|left, right| self.graph[*left].cmp(&self.graph[*right]));
            for dependent in dependents {
                if visited.insert(dependent) {
                    queue.push_back(dependent);
                }
            }
        }

        dependent_modules
    }

    fn module_indices(&self) -> HashMap<&Utf8Path, NodeIndex> {
        self.graph
            .node_indices()
            .map(|index| (self.graph[index].as_path(), index))
            .collect()
    }
}

fn is_documentation(file: &Utf8Path) -> bool {
    matches!(file.extension(), Some("md" | "markdown"))
}

fn is_global_terragrunt_file(file: &Utf8Path) -> bool {
    file.starts_with("terragrunt")
        && !file.starts_with("terragrunt/accounts")
        && !file.starts_with("terragrunt/modules")
}

fn account_for_account_level_file(file: &Utf8Path) -> Option<&str> {
    let relative = file.strip_prefix("terragrunt/accounts").ok()?;
    let mut components = relative.components();
    let account = components.next()?.as_str();

    // A file directly in the account directory affects every state in it. A
    // file below the next component belongs to one specific state instead.
    (components.count() == 1).then_some(account)
}

fn add_node(
    graph: &mut Graph<Utf8PathBuf, i32>,
    dir: Utf8PathBuf,
    indices: &mut HashMap<Utf8PathBuf, NodeIndex>,
    outdated_packages: Option<&BTreeSet<Utf8PathBuf>>,
) -> NodeIndex {
    let label = if let Some(outdated_packages) = outdated_packages {
        // add an emoji to the path just for the graph visualization.
        if outdated_packages.contains(&dir) {
            // the module isn't up-to-date and it needs to be updated.
            dir.join(" ❌")
        } else if dir.join(LOCKFILE).exists() {
            // the module isn't in the outdated packages and it contains a lockfile, so it's up-to-date
            dir.join(" ✅")
        } else {
            // The module doesn't contain a lockfile, so we don't need to update it.
            dir.clone()
        }
    } else {
        dir.clone()
    };
    debug!("Adding node: {:?}", label);
    let node_index = graph.add_node(label.clone());
    indices.insert(dir, node_index);
    node_index
}

/// Get the modules a Terraform file depends on: the local paths in its
/// `source = "path"` attributes. Terraform doesn't allow interpolation in
/// module sources, so they're relative paths.
///
/// Terragrunt units get their dependencies from `terragrunt find` instead.
/// Other `.hcl` files have no dependencies of their own: Terragrunt files, like
/// `root.hcl`, are evaluated as part of the units that include them, and the
/// others, like lockfiles, Packer templates and Terraform tests
/// (`.tftest.hcl`), are never part of a root module's configuration, so their
/// references don't affect applies.
fn get_dependencies(file: &Utf8Path) -> Vec<Utf8PathBuf> {
    if file.extension() != Some("tf") {
        return vec![];
    }
    let dir = file.parent().unwrap();
    fs_err::read_to_string(file)
        .expect("could not read file")
        .lines()
        .filter_map(get_attribute)
        .filter(|(name, _)| *name == "source")
        .map(|(_, value)| strip_source(value))
        // Skip registry modules like `hashicorp/aws`.
        .filter(|value| value.starts_with('.'))
        .map(|value| {
            let relative_path = get_relative_path(&dir.join(value));
            debug!("found dependency {relative_path:?} of {file}");
            relative_path
        })
        .collect()
}

/// Get the directories of the Terragrunt units among `files`, relative to the
/// current directory.
fn get_unit_dirs(files: &[Utf8PathBuf]) -> BTreeSet<Utf8PathBuf> {
    files
        .iter()
        .filter(|file| file.file_name() == Some(TERRAGRUNT_UNIT_FILE))
        .map(dir::get_stripped_parent)
        .collect()
}

/// Build a walker of the files below `root`, skipping nested git checkouts,
/// like worktrees, which aren't part of the repository, so infratk must not
/// apply their modules.
fn walker(root: &Utf8Path) -> ignore::WalkBuilder {
    let mut walker = ignore::WalkBuilder::new(root);
    walker.filter_entry(|entry| {
        let is_dir = entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir());
        entry.depth() == 0 || !is_dir || !entry.path().join(".git").exists()
    });
    walker
}

/// Get the directories below `root` containing Terraform or Terragrunt
/// files, relative to `root`.
pub fn get_all_modules(root: &Utf8Path) -> Vec<Utf8PathBuf> {
    // Use BTreeSet for alphabetical order.
    let mut dirs = BTreeSet::new();

    for entry in walker(root).build() {
        let entry = entry.expect("invalid entry");
        let file_type = entry.file_type().expect("unknown file type");
        if !file_type.is_dir() {
            let parent = entry.path().parent().expect("file without parent");
            let utf8_parent = Utf8Path::from_path(parent).expect("invalid utf-8 path");
            let stripped_parent = utf8_parent
                .strip_prefix(root)
                .unwrap_or(utf8_parent)
                .to_path_buf();

            // Once a module directory was recorded, skip checking more files in it.
            if dirs.contains(&stripped_parent) {
                continue;
            }

            if entry.path().extension() == Some("tf".as_ref())
                || entry.path().extension() == Some("hcl".as_ref())
            {
                dirs.insert(stripped_parent);
            }
        }
    }

    assert!(
        !dirs.is_empty(),
        "no terragrunt/terraform modules found in this repository"
    );
    dirs.into_iter().collect()
}

/// Get all the files below `root` that might contain a dependency.
pub fn get_all_tf_and_hcl_files(root: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut files = vec![];
    let walker = walker(root)
        // Read hidden files
        .hidden(false)
        .build();

    for entry in walker {
        let entry = entry.expect("invalid entry");
        let file_type = entry.file_type().expect("unknown file type");
        if !file_type.is_dir()
            && (entry.path().extension() == Some("tf".as_ref())
                || entry.path().extension() == Some("hcl".as_ref()))
        {
            let path = entry.path().to_path_buf();
            let utf8path = Utf8PathBuf::from_path_buf(path).unwrap();
            files.push(utf8path);
        }
    }
    files
}

/// Get the name and the raw value of a `name = value` attribute line,
/// formatted like `terraform fmt` does.
fn get_attribute(line: &str) -> Option<(&str, &str)> {
    let mut tokens = line.split_whitespace();
    let name = tokens.next()?;
    if tokens.next()? != "=" {
        return None;
    }
    Some((name, tokens.next()?))
}

/// Strip quotes, the `git::` prefix and the query, like `?ref=v1`, from a
/// source.
fn strip_source(value: &str) -> &str {
    let value = value.trim_matches('"').trim_start_matches("git::");
    value.split('?').next().unwrap_or(value)
}

fn get_relative_path(path: &Utf8Path) -> Utf8PathBuf {
    // canonicalize to convert `a/b/../c` to `a/c`
    let canonicalized = match path.canonicalize_utf8() {
        Ok(c) => c,
        Err(err) => {
            warn!("Could not canonicalize path {path}: {err:?}");
            path.to_path_buf()
        }
    };
    dir::strip_current_dir(&canonicalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino_tempfile::Utf8TempDir;

    #[test]
    fn dependencies_are_read() {
        let temp = Utf8TempDir::new().unwrap();
        let content = r#"
                        source = "../aaaa"
                "#;
        let tf_file = temp.path().join("module/main.tf");
        write_file(&tf_file, content);
        let dependencies = get_dependencies(&tf_file);
        assert_eq!(dependencies.len(), 1);

        // Terragrunt evaluates its own files, and other `.hcl` files aren't
        // part of a root module.
        let hcl_file = temp.path().join("module/root.hcl");
        write_file(&hcl_file, content);
        assert!(get_dependencies(&hcl_file).is_empty());
    }

    #[test]
    fn reusable_module_change_selects_dependent_state() {
        let temp = Utf8TempDir::new().unwrap();
        let reusable_module = temp.path().join("terragrunt/modules/runtime");
        let other_module = temp.path().join("terragrunt/modules/database");
        let dependent_state = temp
            .path()
            .join("terragrunt/accounts/production/billing-api");
        // Named like the reusable module, but uses another one.
        let same_named_state = temp.path().join("terragrunt/accounts/production/runtime");
        let reusable_module_file = reusable_module.join("main.tf");
        let other_module_file = other_module.join("main.tf");

        let graph = build_graph(
            &[
                reusable_module_file.clone(),
                other_module_file.clone(),
                dependent_state.join(TERRAGRUNT_UNIT_FILE),
                same_named_state.join(TERRAGRUNT_UNIT_FILE),
            ],
            vec![
                unit(&dependent_state, &[], &[&reusable_module_file]),
                unit(&same_named_state, &[], &[&other_module_file]),
            ],
        );

        assert_eq!(
            graph.get_affected_modules(&[reusable_module_file]),
            vec![reusable_module, dependent_state]
        );
    }

    #[test]
    fn units_depending_on_affected_units_are_selected_after_them() {
        let temp = Utf8TempDir::new().unwrap();
        let module = temp.path().join("terragrunt/modules/aws-organization");
        let module_file = module.join("main.tf");
        let organization = temp
            .path()
            .join("terragrunt/accounts/root/aws-organization");
        // Named to sort before the unit it depends on, e.g. through a
        // `dependencies` block.
        let cloudtrail = temp.path().join("terragrunt/accounts/root/a-cloudtrail");

        let graph = build_graph(
            &[
                module_file.clone(),
                organization.join(TERRAGRUNT_UNIT_FILE),
                cloudtrail.join(TERRAGRUNT_UNIT_FILE),
            ],
            vec![
                unit(&organization, &[], &[&module_file]),
                unit(&cloudtrail, &[&organization], &[]),
            ],
        );

        // The unit using the module must be applied before the unit depending
        // on it.
        assert_eq!(
            graph.get_affected_modules(&[module_file]),
            vec![module, organization, cloudtrail]
        );
    }

    #[test]
    fn affected_modules_are_ordered_prerequisites_first() {
        let mut graph = Graph::new();
        let reusable = graph.add_node(Utf8PathBuf::from("terragrunt/modules/network"));
        let prerequisite =
            graph.add_node(Utf8PathBuf::from("terragrunt/accounts/production/z-vpc"));
        let middle = graph.add_node(Utf8PathBuf::from(
            "terragrunt/accounts/production/b-cluster",
        ));
        let dependent = graph.add_node(Utf8PathBuf::from(
            "terragrunt/accounts/production/a-service",
        ));
        graph.add_edge(prerequisite, reusable, 0);
        graph.add_edge(middle, prerequisite, 0);
        graph.add_edge(dependent, middle, 0);
        let graph = ModulesGraph { graph };

        assert_eq!(
            graph.get_affected_modules(&["terragrunt/modules/network/main.tf"]),
            vec![
                Utf8PathBuf::from("terragrunt/modules/network"),
                Utf8PathBuf::from("terragrunt/accounts/production/z-vpc"),
                Utf8PathBuf::from("terragrunt/accounts/production/b-cluster"),
                Utf8PathBuf::from("terragrunt/accounts/production/a-service"),
            ]
        );
    }

    #[test]
    fn documentation_changes_do_not_select_modules() {
        let mut graph = Graph::new();
        graph.add_node(Utf8PathBuf::from("terragrunt"));
        let reusable = graph.add_node(Utf8PathBuf::from("terragrunt/modules/service"));
        let state = graph.add_node(Utf8PathBuf::from("terragrunt/accounts/production/service"));
        graph.add_edge(state, reusable, 0);
        let graph = ModulesGraph { graph };

        // Documentation must be ignored before global, account, and closest-module
        // selection, including documentation inside a reusable module.
        for file in [
            "README.md",
            "terragrunt/README.md",
            "terragrunt/docs/setup.markdown",
            "terragrunt/accounts/production/README.md",
            "terragrunt/accounts/production/service/README.md",
            "terragrunt/modules/service/README.md",
        ] {
            assert!(
                graph.get_affected_modules(&[file]).is_empty(),
                "documentation change selected modules: {file}"
            );
        }
    }

    #[test]
    fn readme_does_not_expand_modules_selected_by_infrastructure_changes() {
        let mut graph = Graph::new();
        graph.add_node(Utf8PathBuf::from("terragrunt"));
        graph.add_node(Utf8PathBuf::from(
            "terragrunt/accounts/production/service-a",
        ));
        graph.add_node(Utf8PathBuf::from(
            "terragrunt/accounts/production/service-b",
        ));
        graph.add_node(Utf8PathBuf::from("terragrunt/accounts/staging/service-a"));
        let graph = ModulesGraph { graph };

        assert_eq!(
            graph.get_affected_modules(&[
                "terragrunt/README.md",
                "terragrunt/accounts/production/service-a/terragrunt.hcl",
            ]),
            vec![Utf8PathBuf::from(
                "terragrunt/accounts/production/service-a"
            )],
        );
    }

    #[test]
    fn global_config_and_helper_changes_select_all_account_states() {
        let mut graph = Graph::new();
        graph.add_node(Utf8PathBuf::from("terragrunt"));
        graph.add_node(Utf8PathBuf::from("terragrunt/modules/service"));
        graph.add_node(Utf8PathBuf::from("terragrunt/accounts/production/service"));
        graph.add_node(Utf8PathBuf::from("terragrunt/accounts/staging/service"));
        let graph = ModulesGraph { graph };

        // Shared configuration also executes a Python helper, so limiting changes
        // to Terraform/HCL extensions would miss infrastructure changes.
        for file in [
            "terragrunt/terragrunt.hcl",
            "terragrunt/terragrunt-locals.py",
        ] {
            assert_eq!(
                graph.get_affected_modules(&[file]),
                vec![
                    Utf8PathBuf::from("terragrunt/accounts/production/service"),
                    Utf8PathBuf::from("terragrunt/accounts/staging/service"),
                ],
                "global change did not select every account: {file}",
            );
        }
    }

    #[test]
    fn account_config_change_selects_all_account_states() {
        let mut graph = Graph::new();
        graph.add_node(Utf8PathBuf::from(
            "terragrunt/accounts/production/service-a",
        ));
        graph.add_node(Utf8PathBuf::from(
            "terragrunt/accounts/production/service-b",
        ));
        graph.add_node(Utf8PathBuf::from("terragrunt/accounts/staging/service-a"));
        let graph = ModulesGraph { graph };

        // Deployment pins are extensionless infrastructure inputs shared by an account.
        for file in [
            "terragrunt/accounts/production/account.json",
            "terragrunt/accounts/production/deployed-ref",
        ] {
            assert_eq!(
                graph.get_affected_modules(&[file]),
                vec![
                    Utf8PathBuf::from("terragrunt/accounts/production/service-a"),
                    Utf8PathBuf::from("terragrunt/accounts/production/service-b"),
                ],
                "account change did not select its states: {file}",
            );
        }
    }

    #[test]
    fn multi_source_traversal_deduplicates_shared_dependents() {
        let mut graph = Graph::new();
        let module_a = graph.add_node(Utf8PathBuf::from("terragrunt/modules/a"));
        let module_b = graph.add_node(Utf8PathBuf::from("terragrunt/modules/b"));
        let state = graph.add_node(Utf8PathBuf::from("terragrunt/accounts/production/service"));
        graph.add_edge(state, module_a, 0);
        graph.add_edge(state, module_b, 0);
        let graph = ModulesGraph { graph };

        assert_eq!(
            graph.get_dependent_modules(&[
                Utf8PathBuf::from("terragrunt/modules/a"),
                Utf8PathBuf::from("terragrunt/modules/b"),
            ]),
            vec![
                Utf8PathBuf::from("terragrunt/modules/a"),
                Utf8PathBuf::from("terragrunt/modules/b"),
                Utf8PathBuf::from("terragrunt/accounts/production/service"),
            ]
        );
    }

    /// Write `content` to `path`, creating its parent directories.
    fn write_file(path: &Utf8Path, content: &str) {
        fs_err::create_dir_all(path.parent().unwrap()).unwrap();
        fs_err::write(path, content).unwrap();
    }

    /// Create the empty `files` and build the graph from them and the `units`
    /// that `terragrunt find` lists.
    fn build_graph(files: &[Utf8PathBuf], units: Vec<Unit>) -> ModulesGraph {
        for file in files {
            write_file(file, "");
        }
        ModulesGraph::from_files(files, units, None)
    }

    /// A unit, as `terragrunt find` lists it.
    fn unit(path: &Utf8Path, dependencies: &[&Utf8Path], reading: &[&Utf8Path]) -> Unit {
        let paths = |paths: &[&Utf8Path]| paths.iter().map(|path| path.to_path_buf()).collect();
        Unit {
            path: path.to_path_buf(),
            dependencies: paths(dependencies),
            reading: paths(reading),
        }
    }

    #[test]
    fn lines_are_parsed() {
        for (line, expected) in [
            (r#"  source = "../a""#, Some(("source", r#""../a""#))),
            ("  source = local.source", Some(("source", "local.source"))),
            (r#"source="../a""#, None),
            ("source =", None),
        ] {
            assert_eq!(get_attribute(line), expected, "{line}");
        }

        for (value, expected) in [
            (r#""../modules//a""#, "../modules//a"),
            (r#""git::../modules//a?ref=v1""#, "../modules//a"),
            (r#""hashicorp/aws""#, "hashicorp/aws"),
        ] {
            assert_eq!(strip_source(value), expected, "{value}");
        }
    }

    #[test]
    fn nested_git_checkouts_are_skipped() {
        let temp = Utf8TempDir::new().unwrap();
        let module = temp.path().join("terragrunt/modules/crates-io");
        let state = temp
            .path()
            .join("terragrunt/accounts/legacy/crates-io-prod/crates-io");
        let module_file = module.join("main.tf");
        // A worktree of the repository, e.g. created by a coding agent.
        let nested = temp.path().join("worktrees/agent");
        let nested_state = nested.join("terragrunt/accounts/legacy/crates-io-prod/crates-io");
        for (path, content) in [
            (module_file.clone(), ""),
            (state.join(TERRAGRUNT_UNIT_FILE), ""),
            (nested.join(".git"), "gitdir: /repo/.git/worktrees/agent"),
            (nested.join("terragrunt/modules/crates-io/main.tf"), ""),
            (nested_state.join(TERRAGRUNT_UNIT_FILE), ""),
        ] {
            write_file(&path, content);
        }

        let files = get_all_tf_and_hcl_files(temp.path());
        assert!(
            !files.iter().any(|file| file.starts_with(&nested)),
            "{files:?}"
        );
        let modules = get_all_modules(temp.path());
        assert!(
            !modules.iter().any(|module| module.starts_with("worktrees")),
            "{modules:?}"
        );
        // Evaluating a unit runs its `run_cmd`s, so infratk only asks
        // `terragrunt find` for the units of the repository.
        assert_eq!(get_unit_dirs(&files), BTreeSet::from([state]));
    }

    #[test]
    fn files_without_root_module_are_reported() {
        let temp = Utf8TempDir::new().unwrap();
        let module = temp.path().join("terragrunt/modules/runtime");
        let state = temp.path().join("terragrunt/accounts/production/runtime");
        let module_file = module.join("main.tf");
        let graph = build_graph(
            &[module_file.clone(), state.join(TERRAGRUNT_UNIT_FILE)],
            vec![unit(&state, &[], &[&module_file])],
        );
        let unknown_file = temp.path().join("scripts/deploy.sh");
        let documentation = module.join("README.md");
        let changed_files = [module_file.clone(), unknown_file.clone(), documentation];

        // Without a lockfile, the unit isn't a root module.
        assert_eq!(
            graph.get_files_without_root_module(&changed_files),
            vec![module_file.as_path(), unknown_file.as_path()]
        );

        write_file(&state.join(LOCKFILE), "");
        assert_eq!(
            graph.get_files_without_root_module(&changed_files),
            vec![unknown_file.as_path()]
        );
    }
}
