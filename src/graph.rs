use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use camino::{Utf8Path, Utf8PathBuf};
use tracing::{debug, warn};

use petgraph::{graph::NodeIndex, Direction, Graph};

use crate::{dir, git, LOCKFILE};

/// File name of a Terragrunt unit's configuration.
const TERRAGRUNT_UNIT_FILE: &str = "terragrunt.hcl";

/// A graph of terragrunt and terraform modules.
pub struct ModulesGraph {
    pub graph: Graph<Utf8PathBuf, i32>,
}

impl ModulesGraph {
    pub fn new(outdated_packages: Option<&BTreeSet<Utf8PathBuf>>) -> Self {
        let repo_root = git::git_root(&git::repo());
        Self::from_files(
            get_all_tf_and_hcl_files(&dir::current_dir()),
            &repo_root,
            outdated_packages,
        )
    }

    /// Build the graph from `files`, resolving Terragrunt's `get_repo_root()`
    /// to `repo_root`.
    fn from_files(
        files: Vec<Utf8PathBuf>,
        repo_root: &Utf8Path,
        outdated_packages: Option<&BTreeSet<Utf8PathBuf>>,
    ) -> Self {
        let mut graph: Graph<Utf8PathBuf, i32> = Graph::new();
        // Collection of `file` - `graph index`.
        let mut indices = HashMap::<Utf8PathBuf, NodeIndex>::new();
        for f in files {
            let f_parent = dir::get_stripped_parent(&f);
            let node_index = indices
                .get(&f_parent)
                .cloned()
                .unwrap_or_else(|| add_node(&mut graph, f_parent, &mut indices, outdated_packages));
            let dependencies = get_dependencies(&f, repo_root);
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

/// Get the modules a file depends on: the local paths in its `source = "path"`
/// and `config_path = "path"` attributes.
///
/// Terragrunt units are evaluated with [`get_unit_dependencies`]. Terraform
/// files only reference modules with relative paths, because Terraform doesn't
/// allow interpolation in module sources. Other `.hcl` files have no
/// dependencies of their own: Terragrunt files, like `root.hcl`, are evaluated
/// as part of the units that include them, and the others, like lockfiles,
/// Packer templates and Terraform tests (`.tftest.hcl`), are never part of a
/// root module's configuration, so their references don't affect applies.
fn get_dependencies(file: &Utf8Path, repo_root: &Utf8Path) -> Vec<Utf8PathBuf> {
    let read = || fs_err::read_to_string(file).expect("could not read file");
    let dependencies = if file.file_name() == Some(TERRAGRUNT_UNIT_FILE) {
        get_unit_dependencies(file, &read(), repo_root)
    } else if file.extension() == Some("tf") {
        let dir = file.parent().unwrap();
        read()
            .lines()
            .filter_map(get_attribute)
            .filter(|(name, _)| matches!(*name, "source" | "config_path"))
            .map(|(_, value)| strip_source(value))
            // Skip registry modules like `hashicorp/aws`.
            .filter(|value| value.starts_with('.'))
            .map(|value| dir.join(value))
            .collect()
    } else {
        vec![]
    };
    dependencies
        .iter()
        .map(|dependency| {
            let relative_path = get_relative_path(dependency);
            debug!("found dependency {relative_path:?} of {file}");
            relative_path
        })
        .collect()
}

/// Get the dependencies of a Terragrunt unit, evaluating Terragrunt path
/// functions and following its `include` blocks: the unit inherits the
/// `config_path`s of the included files and, unless it sets its own, their
/// `terraform.source`.
fn get_unit_dependencies(unit: &Utf8Path, content: &str, repo_root: &Utf8Path) -> Vec<Utf8PathBuf> {
    let unit_dir = unit.parent().unwrap();
    let context = UnitContext {
        repo_root,
        terragrunt_dir: unit_dir,
        parent_terragrunt_dir: None,
    };
    let unit_file = TerragruntFile::parse(content);
    unit_file.warn_if_unreliable(unit, unit_dir);
    let references = context.get_references(unit, unit_file.references);
    // Registry and remote sources aren't references, so a unit using one also
    // gets the included source: an extra dependency is better than a missing one.
    let has_source = references
        .iter()
        .any(|(attribute, _)| *attribute == "source");
    let mut dependencies = references
        .into_iter()
        .filter_map(|(_, path)| path)
        .collect::<Vec<_>>();

    let unparsed_includes = unit_file.unparsed_includes;
    if unparsed_includes > 0 {
        warn!(
            "Can't follow {unparsed_includes} include(s) of {}, so infratk ignores the modules \
             they reference and might miss modules affected by your changes",
            dir::strip_current_dir(unit)
        );
    }
    for name in unit_file.included_files {
        let Some(included) = find_in_parent_folders(unit_dir, name) else {
            warn!(
                "Can't find {name}, included by {}, so infratk ignores the modules it references",
                dir::strip_current_dir(unit)
            );
            continue;
        };
        let included_content =
            fs_err::read_to_string(&included).expect("could not read included file");
        let context = UnitContext {
            parent_terragrunt_dir: included.parent(),
            ..context
        };
        let included_file = TerragruntFile::parse(&included_content);
        included_file.warn_if_unreliable(&included, unit_dir);
        let included_references = included_file
            .references
            .into_iter()
            // The unit's own `source` overrides the included one, so infratk
            // doesn't evaluate it.
            .filter(|(attribute, _)| !has_source || *attribute != "source");
        dependencies.extend(
            context
                .get_references(&included, included_references)
                .into_iter()
                .filter_map(|(_, path)| path),
        );
    }
    dependencies
}

/// Values of the Terragrunt path functions while evaluating a unit.
#[derive(Clone, Copy)]
struct UnitContext<'a> {
    /// `get_repo_root()`.
    repo_root: &'a Utf8Path,
    /// `get_terragrunt_dir()`: the unit's directory, also in included files.
    terragrunt_dir: &'a Utf8Path,
    /// `get_parent_terragrunt_dir()`: the directory of the included file being
    /// evaluated. `None` in the unit's own file, where Terragrunt resolves it
    /// to the directory of an included file, so infratk can't evaluate it.
    parent_terragrunt_dir: Option<&'a Utf8Path>,
}

impl UnitContext<'_> {
    /// Evaluate the `(attribute, value)` references of `file`, read by
    /// [`TerragruntFile::parse`], for this unit, returning the attribute name
    /// and the local path of each, and skipping registry and remote sources.
    ///
    /// The path is `None` if infratk can't evaluate the value. Rather than
    /// failing silently, it warns that it might miss affected modules.
    fn get_references<'c>(
        &self,
        file: &Utf8Path,
        references_in_file: impl IntoIterator<Item = (&'c str, &'c str)>,
    ) -> Vec<(&'c str, Option<Utf8PathBuf>)> {
        let mut references = vec![];
        for (attribute, value) in references_in_file {
            let Some(path) = self.evaluate(value) else {
                warn!(
                    "Can't evaluate `{attribute} = {value}` in {} (unit {}), so infratk ignores it \
                     and might miss modules affected by your changes",
                    dir::strip_current_dir(file),
                    dir::strip_current_dir(self.terragrunt_dir)
                );
                references.push((attribute, None));
                continue;
            };
            // Skip registry and remote modules.
            if path.starts_with('.') || Utf8Path::new(&path).is_absolute() {
                // Relative paths are relative to the unit, also in included files.
                references.push((attribute, Some(self.terragrunt_dir.join(path))));
            }
        }
        references
    }

    /// Evaluate the Terragrunt path functions in a string value.
    /// Return `None` if the value contains other expressions, or
    /// `get_parent_terragrunt_dir()` outside included files.
    fn evaluate(&self, value: &str) -> Option<String> {
        if !value.starts_with('"') {
            // An expression, like `local.source`.
            return None;
        }
        let basename = |dir: &Utf8Path| dir.file_name().unwrap_or_default().to_string();
        let mut value = strip_source(value)
            .replace("${get_repo_root()}", self.repo_root.as_str())
            .replace("${get_terragrunt_dir()}", self.terragrunt_dir.as_str())
            .replace(
                "${basename(get_terragrunt_dir())}",
                &basename(self.terragrunt_dir),
            );
        if let Some(parent_terragrunt_dir) = self.parent_terragrunt_dir {
            value = value
                .replace(
                    "${get_parent_terragrunt_dir()}",
                    parent_terragrunt_dir.as_str(),
                )
                .replace(
                    "${basename(get_parent_terragrunt_dir())}",
                    &basename(parent_terragrunt_dir),
                );
        }
        (!value.contains("${")).then_some(value)
    }
}

/// Find `name` in the folders above `dir`, like Terragrunt's
/// `find_in_parent_folders`.
fn find_in_parent_folders(dir: &Utf8Path, name: &str) -> Option<Utf8PathBuf> {
    dir.ancestors()
        .skip(1)
        .map(|folder| folder.join(name))
        .find(|file| file.is_file())
}

/// Build a walker of the files below `root`, skipping nested git checkouts,
/// like worktrees, which aren't part of the repository. Terragrunt resolves
/// `get_repo_root()` to the checkout's own root, while infratk would resolve
/// it to this repository's root, and infratk must not apply their modules.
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

// The code below parses files line by line, assuming they're formatted with
// `terragrunt hcl fmt` or `terraform fmt`:
// - One attribute per line, with spaces around `=`, like `source = "x"`.
// - Top-level block headers, like `terraform {`, `include "root" {` or
//   `inputs = {`, start at column 0 and end with `{`, possibly followed by a
//   `#`, `//` or `/* */` comment, nested lines are indented, and the `}`
//   closing a top-level block is at column 0. A top-level block can also be on
//   one line, like `terraform { source = "x" }`, if it has a single attribute.
// - Multi-line `/* */` comments start at the beginning of a line.
// - Heredocs start with `<<ID` or `<<-ID` as the last token of a line,
//   immediately followed by the newline, and end with a line containing only
//   `ID`. Their lines, which can be at column 0, are skipped.
// It doesn't recognize other shapes, like `source="x"`.

/// What infratk reads from a Terragrunt file: a unit or a file it includes.
#[derive(Default)]
struct TerragruntFile<'a> {
    /// Attribute name and raw value of the module source, i.e. the `source`
    /// attributes of the top-level `terraform` block, and of the
    /// `config_path` attributes, e.g. of `dependency` blocks. Other `source`
    /// attributes, e.g. in `locals` or `inputs`, aren't module sources.
    references: Vec<(&'a str, &'a str)>,
    /// Names of the files included with `path = find_in_parent_folders("name")`.
    included_files: Vec<&'a str>,
    /// Number of `include` blocks whose path infratk can't parse, e.g. because
    /// it uses another function.
    unparsed_includes: usize,
    /// Whether a heredoc is still open at the end of the file, so infratk
    /// skipped the rest of the file, e.g. because it misread a line.
    unterminated_heredoc: bool,
}

impl<'a> TerragruntFile<'a> {
    fn parse(content: &'a str) -> Self {
        let mut file = Self::default();
        let mut include_blocks: usize = 0;
        // First token of the header of the top-level block containing the
        // line, e.g. `terraform` for `terraform {`.
        let mut block = None;
        let mut in_multi_line_comment = false;
        // Identifier closing the heredoc containing the line.
        let mut heredoc_end = None;
        for line in content.lines() {
            let trimmed = line.trim();
            if let Some(end) = heredoc_end {
                // A heredoc doesn't change the block.
                if trimmed == end {
                    heredoc_end = None;
                }
                continue;
            }
            if in_multi_line_comment || trimmed.starts_with("/*") {
                in_multi_line_comment = !trimmed.contains("*/");
                continue;
            }
            let Some(first_token) = line.split_whitespace().next() else {
                continue;
            };
            if first_token.starts_with(['#', '/']) {
                // A comment.
                continue;
            }
            // A heredoc opener is immediately followed by the newline, so look
            // for it on the whole line: stripping the ` # x` in a string like
            // `"cat <<EOF # x"` would make `<<EOF` look like an opener.
            heredoc_end = get_heredoc_end(line);
            let code = strip_comment(line);
            if line.starts_with(char::is_whitespace) {
                file.read_attribute(block, line);
                continue;
            }
            // A block header or closing `}`, a one-line block, or an attribute.
            if first_token == "include" {
                include_blocks += 1;
            }
            block = None;
            if let Some((_, body)) = code.strip_suffix('}').and_then(|l| l.split_once('{')) {
                // A one-line block, like `terraform { source = "x" }`.
                file.read_attribute(Some(first_token), body);
            } else {
                block = code.ends_with('{').then_some(first_token);
            }
        }
        file.unparsed_includes = include_blocks.saturating_sub(file.included_files.len());
        file.unterminated_heredoc = heredoc_end.is_some();
        file
    }

    /// Warn if infratk can't parse `path`, read for the unit in `unit_dir`,
    /// reliably.
    fn warn_if_unreliable(&self, path: &Utf8Path, unit_dir: &Utf8Path) {
        if self.unterminated_heredoc {
            warn!(
                "Can't find the end of a heredoc in {} (unit {}), so infratk can't parse the \
                 file reliably and might miss modules affected by your changes",
                dir::strip_current_dir(path),
                dir::strip_current_dir(unit_dir)
            );
        }
    }

    /// Read the attribute on `line`, if it's a reference or an include path.
    /// `block` is the first token of the top-level block containing it.
    fn read_attribute(&mut self, block: Option<&str>, line: &'a str) {
        let Some((name, value)) = get_attribute(line) else {
            return;
        };
        match (block, name) {
            (Some("terraform"), "source") | (_, "config_path") => {
                self.references.push((name, value));
            }
            (Some("include"), "path") => {
                self.included_files
                    .extend(get_file_found_in_parent_folders(value));
            }
            _ => {}
        }
    }
}

/// Strip a trailing ` # comment`, ` // comment` or ` /* comment */`, and
/// trailing whitespace.
fn strip_comment(line: &str) -> &str {
    let end = [" #", " //", " /*"]
        .into_iter()
        .filter_map(|comment| line.find(comment))
        .min()
        .unwrap_or(line.len());
    line[..end].trim_end()
}

/// Get `ID` if the last token of `line` starts a heredoc, i.e. is `<<ID` or
/// `<<-ID`. A quoted `<<ID`, like in `"cat <<EOF > x"` or
/// `"cat <<EOF # x"`, doesn't.
fn get_heredoc_end(line: &str) -> Option<&str> {
    let opener = line.split_whitespace().next_back()?.strip_prefix("<<")?;
    let id = opener.strip_prefix('-').unwrap_or(opener);
    let mut chars = id.chars();
    let is_id = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    is_id.then_some(id)
}

/// Get the name and the raw value of a `name = value` attribute line.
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

/// Get `name` from a `find_in_parent_folders("name")` value.
fn get_file_found_in_parent_folders(value: &str) -> Option<&str> {
    let (name, _) = value
        .strip_prefix("find_in_parent_folders(\"")?
        .split_once('"')?;
    Some(name)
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
        let dependencies = get_dependencies(&tf_file, temp.path());
        assert_eq!(dependencies.len(), 1);

        // Terragrunt files are only evaluated through the units including
        // them, and other `.hcl` files aren't part of a root module.
        let hcl_file = temp.path().join("module/root.hcl");
        write_file(&hcl_file, content);
        assert!(get_dependencies(&hcl_file, temp.path()).is_empty());
    }

    #[test]
    fn reusable_module_change_selects_dependent_state() {
        let temp = Utf8TempDir::new().unwrap();
        let reusable_module = temp.path().join("terragrunt/modules/runtime");
        let dependent_state = temp
            .path()
            .join("terragrunt/accounts/production/billing-api");
        // Named like the reusable module, but depends on another one.
        let same_named_state = temp.path().join("terragrunt/accounts/production/runtime");
        let reusable_module_file = reusable_module.join("main.tf");

        let graph = build_graph(
            temp.path(),
            &[
                (reusable_module_file.clone(), ""),
                (temp.path().join("terragrunt/modules/database/main.tf"), ""),
                (
                    dependent_state.join(TERRAGRUNT_UNIT_FILE),
                    r#"
terraform {
    source = "../../../modules//runtime"
}
"#,
                ),
                (
                    same_named_state.join(TERRAGRUNT_UNIT_FILE),
                    r#"
terraform {
    source = "../../../modules//database"
}
"#,
                ),
            ],
        );

        assert_eq!(
            graph.get_affected_modules(&[reusable_module_file]),
            vec![reusable_module, dependent_state]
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

    /// Write the `(path, content)` files and build the graph from them.
    fn build_graph(repo_root: &Utf8Path, files: &[(Utf8PathBuf, &str)]) -> ModulesGraph {
        for (path, content) in files {
            write_file(path, content);
        }
        let paths = files.iter().map(|(path, _)| path.clone()).collect();
        ModulesGraph::from_files(paths, repo_root, None)
    }

    const ROOT_HCL: &str = r#"
locals {
  state_name = basename(get_terragrunt_dir())
}

terraform {
  source = "${get_parent_terragrunt_dir()}/modules//${basename(get_terragrunt_dir())}"
}

generate "providers" {
  path = "terragrunt-generated-provider.tf"
}
"#;

    const INCLUDE_ROOT: &str = r#"
include "root" {
  path = find_in_parent_folders("root.hcl")
}
"#;

    #[test]
    fn repo_root_and_terragrunt_dir_are_resolved() {
        let temp = Utf8TempDir::new().unwrap();
        let module = temp.path().join("terragrunt/modules/crates-io");
        // Named unlike its module, which it doesn't inherit from root.hcl.
        let unit = temp
            .path()
            .join("terragrunt/accounts/legacy/crates-io-prod/app");
        // Only depends on the module through `unit`.
        let dependent_unit = temp
            .path()
            .join("terragrunt/accounts/legacy/crates-io-prod/dependent");
        let module_file = module.join("main.tf");

        let graph = build_graph(
            temp.path(),
            &[
                (module_file.clone(), ""),
                (temp.path().join("terragrunt/root.hcl"), ROOT_HCL),
                (
                    unit.join(TERRAGRUNT_UNIT_FILE),
                    &format!(
                        r#"
terraform {{
  source = "${{get_repo_root()}}//terragrunt/modules/crates-io"
}}
{INCLUDE_ROOT}"#
                    ),
                ),
                (
                    dependent_unit.join(TERRAGRUNT_UNIT_FILE),
                    r#"
dependency "app" {
  config_path = "${get_terragrunt_dir()}/../app"
}
"#,
                ),
            ],
        );

        assert_eq!(
            graph.get_affected_modules(&[module_file]),
            vec![module, unit, dependent_unit]
        );
    }

    #[test]
    fn unit_inherits_included_source_unless_it_sets_its_own() {
        let temp = Utf8TempDir::new().unwrap();
        let rustup_module = temp.path().join("terragrunt/modules/rustup");
        let custom_module = temp.path().join("terragrunt/modules/custom");
        // Inherits `modules/rustup`, named like its directory.
        let inheriting_unit = temp.path().join("terragrunt/accounts/prod/rustup");
        // Named like `modules/rustup` too, but sets its own source.
        let overriding_unit = temp.path().join("terragrunt/accounts/staging/rustup");
        let rustup_file = rustup_module.join("main.tf");
        let custom_file = custom_module.join("main.tf");

        let graph = build_graph(
            temp.path(),
            &[
                (rustup_file.clone(), ""),
                (custom_file.clone(), ""),
                (temp.path().join("terragrunt/root.hcl"), ROOT_HCL),
                (inheriting_unit.join(TERRAGRUNT_UNIT_FILE), INCLUDE_ROOT),
                (
                    overriding_unit.join(TERRAGRUNT_UNIT_FILE),
                    &format!(
                        r#"
terraform {{
  source = "../../../modules//custom"
}}
{INCLUDE_ROOT}"#
                    ),
                ),
            ],
        );

        assert_eq!(
            graph.get_affected_modules(&[rustup_file]),
            vec![rustup_module, inheriting_unit]
        );
        assert_eq!(
            graph.get_affected_modules(&[custom_file]),
            vec![custom_module, overriding_unit]
        );
        // root.hcl is only evaluated for the units including it.
        assert!(
            !graph
                .graph
                .node_weights()
                .any(|module| module.ends_with("modules/terragrunt")),
            "root.hcl was evaluated on its own"
        );
    }

    #[test]
    fn unresolvable_source_still_overrides_included_source() {
        let temp = Utf8TempDir::new().unwrap();
        let unit_file = temp
            .path()
            .join("terragrunt/accounts/prod/rustup")
            .join(TERRAGRUNT_UNIT_FILE);
        write_file(&temp.path().join("terragrunt/modules/rustup/main.tf"), "");
        write_file(&temp.path().join("terragrunt/root.hcl"), ROOT_HCL);
        write_file(
            &unit_file,
            &format!(
                r#"
terraform {{
  source = "${{local.modules}}//rustup"
}}
{INCLUDE_ROOT}"#
            ),
        );

        assert!(get_dependencies(&unit_file, temp.path()).is_empty());
    }

    #[test]
    fn included_config_path_is_relative_to_the_unit() {
        let temp = Utf8TempDir::new().unwrap();
        let account = temp.path().join("terragrunt/accounts/dev-desktops-prod");
        let web_module = temp.path().join("terragrunt/modules/web");
        let network_module = temp.path().join("terragrunt/modules/network");
        let web_unit = account.join("web");
        let network_unit = account.join("network");
        let web_file = web_module.join("main.tf");
        let network_file = network_module.join("main.tf");

        let graph = build_graph(
            temp.path(),
            &[
                (web_file.clone(), ""),
                (network_file.clone(), ""),
                (temp.path().join("terragrunt/root.hcl"), ROOT_HCL),
                (
                    web_unit.join(TERRAGRUNT_UNIT_FILE),
                    &format!(
                        r#"{INCLUDE_ROOT}
include "azure" {{
  path = find_in_parent_folders("azure-provider.hcl")
}}
"#
                    ),
                ),
                (network_unit.join(TERRAGRUNT_UNIT_FILE), INCLUDE_ROOT),
                // Like `ModulesGraph::new`, which reads all `.tf` and `.hcl`
                // files. Relative to the including unit, not to the account
                // directory.
                (
                    account.join("azure-provider.hcl"),
                    r#"
dependency "network" {
  config_path = "../network"
}
"#,
                ),
            ],
        );

        // azure-provider.hcl isn't evaluated on its own.
        assert!(
            !graph
                .graph
                .node_weights()
                .any(|module| module.as_str().contains("..")),
            "azure-provider.hcl was evaluated on its own"
        );
        assert_eq!(
            graph.get_affected_modules(&[network_file]),
            vec![network_module, network_unit, web_unit.clone()]
        );
        // The second include doesn't hide the source inherited from root.hcl.
        assert_eq!(
            graph.get_affected_modules(&[web_file]),
            vec![web_module, web_unit]
        );
    }

    #[test]
    fn terragrunt_functions_are_evaluated() {
        let unit = UnitContext {
            repo_root: Utf8Path::new("/repo"),
            terragrunt_dir: Utf8Path::new("/repo/terragrunt/accounts/prod/rustup"),
            parent_terragrunt_dir: None,
        };
        // Evaluating a file included by the unit.
        let included = UnitContext {
            parent_terragrunt_dir: Some(Utf8Path::new("/repo/terragrunt")),
            ..unit
        };
        for (value, in_unit, in_included) in [
            (
                r#""${basename(get_terragrunt_dir())}""#,
                Some("rustup"),
                Some("rustup"),
            ),
            // In the unit, Terragrunt resolves it to an included file's directory.
            (
                r#""${get_parent_terragrunt_dir()}/modules//rustup""#,
                None,
                Some("/repo/terragrunt/modules//rustup"),
            ),
            (
                r#""${basename(get_parent_terragrunt_dir())}""#,
                None,
                Some("terragrunt"),
            ),
            (r#""${local.modules}//rustup""#, None, None),
            ("local.source", None, None),
        ] {
            assert_eq!(unit.evaluate(value).as_deref(), in_unit, "{value}");
            assert_eq!(included.evaluate(value).as_deref(), in_included, "{value}");
        }
    }

    #[test]
    fn terragrunt_files_are_parsed() {
        let parse = |content| {
            let file = TerragruntFile::parse(content);
            (file.references, file.included_files, file.unparsed_includes)
        };

        // Only the `terraform` block's `source` is a module source, comments
        // don't change which block a line is in, and heredoc lines, like the
        // `source` in the `generate` block, aren't attributes.
        assert_eq!(
            parse(
                r#"
# A comment {
locals {
  source = "./a"
}

generate "providers" {
  contents = <<-EOT
terraform {
  source = "./b"
}
provider "aws" {
}
  EOT
}

/*
terraform {
  source = "./old"
}
*/

terraform { # A comment.
  # A comment.
  source = "${get_parent_terragrunt_dir()}/modules//x"
}

dependency "c" {
  config_path = "../c"
}

inputs = {
  source = local.source
}
"#
            ),
            (
                vec![
                    ("source", r#""${get_parent_terragrunt_dir()}/modules//x""#),
                    ("config_path", r#""../c""#),
                ],
                vec![],
                0
            )
        );

        // One-line blocks and a header with a comment. A `path` outside an
        // `include` block isn't an include path.
        assert_eq!(
            parse(
                r#"
include "root" { // A comment.
  path = find_in_parent_folders("root.hcl")
}
include "azure" { path = find_in_parent_folders("azure-provider.hcl") }
terraform { source = "../modules//a" }
dependency "b" { config_path = "../b" } # A comment.

locals {
  path = find_in_parent_folders("account.json")
}
"#
            ),
            (
                vec![
                    ("source", r#""../modules//a""#),
                    ("config_path", r#""../b""#)
                ],
                vec!["root.hcl", "azure-provider.hcl"],
                0
            )
        );

        // Heredocs don't change the block, a quoted `<<EOF` doesn't start a
        // heredoc, and a header can have a `/* */` comment.
        for content in [
            r#"
terraform {
  before_hook "x" {
    commands = ["apply"]
    execute  = ["bash", "-c", <<EOF
echo hi
EOF
    ]
  }
  source = "../a"
}
"#,
            r#"
generate "script" {
  contents = "cat <<EOF > x"
}
terraform {
  source = "../a"
}
"#,
            r#"
terraform { /* Use the shared module. */
  source = "../a"
}
"#,
            // The ` #` is in the string, so `<<EOF` isn't the last token.
            r#"
terraform {
  before_hook "x" {
    commands = ["apply"]
    execute  = ["bash", "-c", "cat > x <<EOF # generated"]
  }
  source = "../a"
}
"#,
        ] {
            let file = TerragruntFile::parse(content);
            assert_eq!(file.references, vec![("source", r#""../a""#)], "{content}");
            assert!(!file.unterminated_heredoc, "{content}");
        }

        // The rest of the file is in the heredoc, so infratk can't read it.
        let unterminated = TerragruntFile::parse(
            r#"
terraform {
  source = "../a"
}
generate "x" {
  contents = <<EOF
dependency "b" {
  config_path = "../b"
}
"#,
        );
        assert_eq!(unterminated.references, vec![("source", r#""../a""#)]);
        assert!(unterminated.unterminated_heredoc);

        let other_functions = r#"
include {
  path = find_in_parent_folders()
}
include "root" { path = "${get_repo_root()}/terragrunt/root.hcl" }
"#;
        assert_eq!(parse(other_functions), (vec![], vec![], 2));
    }

    #[test]
    fn lines_are_parsed() {
        for (line, expected) in [
            (r#"  source = "../a""#, Some(("source", r#""../a""#))),
            (
                r#"config_path = "${get_terragrunt_dir()}/../a""#,
                Some(("config_path", r#""${get_terragrunt_dir()}/../a""#)),
            ),
            ("  source = local.source", Some(("source", "local.source"))),
            (
                r#"  path = find_in_parent_folders("root.hcl")"#,
                Some(("path", r#"find_in_parent_folders("root.hcl")"#)),
            ),
            (r#"source="../a""#, None),
            (r#"path=find_in_parent_folders("a.hcl")"#, None),
            (r#"terraform { source = "../a" }"#, None),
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

        for (line, expected) in [
            ("  contents = <<EOT", Some("EOT")),
            ("  contents = <<EOT  ", Some("EOT")),
            ("  contents = <<-EOT_1", Some("EOT_1")),
            (r#"  execute = ["bash", "-c", <<EOF"#, Some("EOF")),
            (r#"  contents = "cat <<EOF > x""#, None),
            (r#"  contents = "<<EOF""#, None),
            (
                r#"  execute = ["bash", "-c", "cat > x <<EOF # generated"]"#,
                None,
            ),
            ("  contents = <<1", None),
            ("  contents = <<", None),
        ] {
            assert_eq!(get_heredoc_end(line), expected, "{line}");
        }

        for (value, expected) in [
            (r#"find_in_parent_folders("root.hcl")"#, Some("root.hcl")),
            ("find_in_parent_folders()", None),
            (r#""terragrunt-generated-provider.tf""#, None),
        ] {
            assert_eq!(get_file_found_in_parent_folders(value), expected, "{value}");
        }
    }

    #[test]
    fn nested_git_checkouts_are_skipped() {
        let temp = Utf8TempDir::new().unwrap();
        let module = temp.path().join("terragrunt/modules/crates-io");
        let unit = temp
            .path()
            .join("terragrunt/accounts/legacy/crates-io-prod/crates-io");
        let module_file = module.join("main.tf");
        // A worktree of the repository, e.g. created by a coding agent.
        let nested = temp.path().join("worktrees/agent");
        let unit_content = r#"
terraform {
  source = "${get_repo_root()}//terragrunt/modules/crates-io"
}
"#;
        for (path, content) in [
            (module_file.clone(), ""),
            (unit.join(TERRAGRUNT_UNIT_FILE), unit_content),
            (nested.join(".git"), "gitdir: /repo/.git/worktrees/agent"),
            (nested.join("terragrunt/modules/crates-io/main.tf"), ""),
            (
                nested
                    .join("terragrunt/accounts/legacy/crates-io-prod/crates-io")
                    .join(TERRAGRUNT_UNIT_FILE),
                unit_content,
            ),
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

        let graph = ModulesGraph::from_files(files, temp.path(), None);
        assert!(
            !graph
                .graph
                .node_weights()
                .any(|module| module.starts_with(&nested)),
            "nested checkout in the graph"
        );
        assert_eq!(
            graph.get_affected_modules(&[module_file]),
            vec![module, unit]
        );
    }

    #[test]
    fn files_without_root_module_are_reported() {
        let temp = Utf8TempDir::new().unwrap();
        let module = temp.path().join("terragrunt/modules/runtime");
        let unit = temp.path().join("terragrunt/accounts/production/runtime");
        let module_file = module.join("main.tf");
        let graph = build_graph(
            temp.path(),
            &[
                (module_file.clone(), ""),
                (
                    unit.join(TERRAGRUNT_UNIT_FILE),
                    r#"
terraform {
  source = "../../../modules//runtime"
}
"#,
                ),
            ],
        );
        let unknown_file = temp.path().join("scripts/deploy.sh");
        let documentation = module.join("README.md");
        let changed_files = [module_file.clone(), unknown_file.clone(), documentation];

        // Without a lockfile, the unit isn't a root module.
        assert_eq!(
            graph.get_files_without_root_module(&changed_files),
            vec![module_file.as_path(), unknown_file.as_path()]
        );

        write_file(&unit.join(LOCKFILE), "");
        assert_eq!(
            graph.get_files_without_root_module(&changed_files),
            vec![unknown_file.as_path()]
        );
    }
}
