//! Resolves Roblox instance requires (`require(script.Parent.Module)`) to files.
//!
//! A require argument is first read into a list of [`InstanceStep`]s, then the
//! steps are walked over the file system following Rojo's conventions:
//!
//! - an `init` module stands for the folder that contains it
//! - `name.lua` and `name.luau` are the children named `name` of their folder
//! - a folder containing a `default.project.json` with a `tree.$path` stands
//!   for that path (this is how Wally and pesde lay out installed packages)

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::nodes::{
    Arguments, AssignStatement, Block, CompoundAssignStatement, Expression, FieldExpression,
    FunctionCall, Identifier, Prefix, Statement, StringExpression, TypeField, Variable,
};
use crate::process::{DefaultVisitor, NodeProcessor, NodeVisitor};
use crate::{utils, DarkluaError, Resources};

const SCRIPT_IDENTIFIER: &str = "script";
const PARENT_PROPERTY: &str = "Parent";
const PROJECT_FILE_NAME: &str = "default.project.json";

/// One step of a path through the Roblox instance tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstanceStep {
    /// The `script` global: the module doing the require.
    Script,
    /// The `Parent` property.
    Parent,
    /// A child, found by name (`.Name`, `["Name"]`, `:FindFirstChild("Name")`
    /// or `:WaitForChild("Name")`).
    Child(String),
}

/// Why a require argument could not be read as an instance path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepsError {
    /// The argument is not an instance path at all (a string, a call to
    /// another function, a local holding some other value...). Another
    /// require mode may still understand it.
    NotAnInstancePath(String),
    /// The argument starts like an instance path but uses a form that cannot
    /// be resolved statically.
    Unsupported(String),
}

impl StepsError {
    pub(crate) fn message(&self) -> &str {
        match self {
            StepsError::NotAnInstancePath(message) | StepsError::Unsupported(message) => message,
        }
    }
}

/// Tracks local variables that hold an instance path, such as
/// `local Packages = script.Parent`, so requires written through them
/// (`require(Packages.Module)`) can be resolved too.
///
/// A local is only treated as an alias when it is never reassigned in the
/// file, since an assignment could make it point anywhere.
#[derive(Debug, Clone, Default)]
pub(crate) struct RobloxAliases {
    scopes: Vec<HashMap<String, Option<Vec<InstanceStep>>>>,
    reassigned: HashSet<String>,
}

impl RobloxAliases {
    pub(crate) fn new(reassigned: HashSet<String>) -> Self {
        Self {
            scopes: Vec::new(),
            reassigned,
        }
    }

    pub(crate) fn push(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub(crate) fn pop(&mut self) {
        self.scopes.pop();
    }

    /// Declares a local that does not hold an instance path, which shadows
    /// any alias (or the `script` global) of the same name.
    pub(crate) fn insert_other(&mut self, name: &str) {
        self.current_scope().insert(name.to_owned(), None);
    }

    /// Declares a local initialized with `value`.
    pub(crate) fn insert_local(&mut self, name: &str, value: Option<&Expression>) {
        let steps = if self.reassigned.contains(name) {
            None
        } else {
            value.and_then(|value| steps_from_expression(value, self).ok())
        };
        self.current_scope().insert(name.to_owned(), steps);
    }

    fn current_scope(&mut self) -> &mut HashMap<String, Option<Vec<InstanceStep>>> {
        if self.scopes.is_empty() {
            self.scopes.push(HashMap::new());
        }
        self.scopes.last_mut().expect("a scope was just pushed")
    }

    /// `None` when the name is not a local, `Some(None)` when it is a local
    /// that does not hold an instance path.
    fn lookup(&self, name: &str) -> Option<Option<&Vec<InstanceStep>>> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .map(Option::as_ref)
    }
}

/// Reads the first argument of a `require` call as instance steps.
pub(crate) fn steps_from_require_call(
    call: &FunctionCall,
    aliases: &RobloxAliases,
) -> Result<Vec<InstanceStep>, StepsError> {
    match call.get_arguments() {
        Arguments::Tuple(tuple) => match tuple.iter_values().next() {
            Some(argument) => steps_from_expression(argument, aliases),
            None => Err(StepsError::NotAnInstancePath(
                "require call without arguments".to_owned(),
            )),
        },
        Arguments::String(_) | Arguments::Table(_) => Err(StepsError::NotAnInstancePath(
            "require argument is not an instance".to_owned(),
        )),
    }
}

fn steps_from_expression(
    expression: &Expression,
    aliases: &RobloxAliases,
) -> Result<Vec<InstanceStep>, StepsError> {
    match expression {
        Expression::Field(field) => {
            let mut steps = steps_from_prefix(field.get_prefix(), aliases)?;
            steps.push(property_or_child(field.get_field().get_name()));
            Ok(steps)
        }
        Expression::Index(index) => {
            let mut steps = steps_from_prefix(index.get_prefix(), aliases)?;
            steps.push(property_or_child(&index_name(index.get_index())?));
            Ok(steps)
        }
        Expression::Call(call) => steps_from_call(call, aliases),
        Expression::Identifier(identifier) => steps_from_identifier(identifier.get_name(), aliases),
        Expression::Parenthese(parenthese) => {
            steps_from_expression(parenthese.inner_expression(), aliases)
        }
        Expression::TypeCast(type_cast) => {
            steps_from_expression(type_cast.get_expression(), aliases)
        }
        _ => Err(StepsError::NotAnInstancePath(
            "expression is not an instance".to_owned(),
        )),
    }
}

fn steps_from_prefix(
    prefix: &Prefix,
    aliases: &RobloxAliases,
) -> Result<Vec<InstanceStep>, StepsError> {
    match prefix {
        Prefix::Field(field) => {
            let mut steps = steps_from_prefix(field.get_prefix(), aliases)?;
            steps.push(property_or_child(field.get_field().get_name()));
            Ok(steps)
        }
        Prefix::Index(index) => {
            let mut steps = steps_from_prefix(index.get_prefix(), aliases)?;
            steps.push(property_or_child(&index_name(index.get_index())?));
            Ok(steps)
        }
        Prefix::Call(call) => steps_from_call(call, aliases),
        Prefix::Identifier(identifier) => steps_from_identifier(identifier.get_name(), aliases),
        Prefix::Parenthese(parenthese) => {
            steps_from_expression(parenthese.inner_expression(), aliases)
        }
        Prefix::TypeInstantiation(_) => Err(StepsError::NotAnInstancePath(
            "expression is not an instance".to_owned(),
        )),
    }
}

fn steps_from_identifier(
    name: &str,
    aliases: &RobloxAliases,
) -> Result<Vec<InstanceStep>, StepsError> {
    match aliases.lookup(name) {
        Some(Some(steps)) => Ok(steps.clone()),
        Some(None) => Err(StepsError::NotAnInstancePath(format!(
            "local `{}` does not hold an instance path known statically",
            name
        ))),
        None if name == SCRIPT_IDENTIFIER => Ok(vec![InstanceStep::Script]),
        None => Err(StepsError::NotAnInstancePath(format!(
            "`{}` is not `script` or a local holding an instance path",
            name
        ))),
    }
}

fn steps_from_call(
    call: &FunctionCall,
    aliases: &RobloxAliases,
) -> Result<Vec<InstanceStep>, StepsError> {
    let method = call.get_method().ok_or_else(|| {
        StepsError::NotAnInstancePath("function call does not return a known instance".to_owned())
    })?;

    let mut steps = steps_from_prefix(call.get_prefix(), aliases)?;

    match method.get_name().as_str() {
        "FindFirstChild" | "WaitForChild" => {}
        other => {
            return Err(StepsError::Unsupported(format!(
                "method `{}` cannot be resolved (only `FindFirstChild` and `WaitForChild` can)",
                other
            )))
        }
    }

    let name = match call.get_arguments() {
        Arguments::String(string) => string.get_string_value().map(str::to_owned),
        Arguments::Tuple(tuple) => match tuple.iter_values().next() {
            Some(Expression::String(string)) => string.get_string_value().map(str::to_owned),
            _ => None,
        },
        Arguments::Table(_) => None,
    }
    .ok_or_else(|| {
        StepsError::Unsupported(format!(
            "`{}` must be called with a string literal",
            method.get_name()
        ))
    })?;

    steps.push(InstanceStep::Child(name));
    Ok(steps)
}

fn index_name(index: &Expression) -> Result<String, StepsError> {
    match index {
        Expression::String(string) => string
            .get_string_value()
            .map(str::to_owned)
            .ok_or_else(|| StepsError::Unsupported("index is not a valid string".to_owned())),
        _ => Err(StepsError::Unsupported(
            "instance indexed with something other than a string literal".to_owned(),
        )),
    }
}

fn property_or_child(name: &str) -> InstanceStep {
    if name == PARENT_PROPERTY {
        InstanceStep::Parent
    } else {
        InstanceStep::Child(name.to_owned())
    }
}

#[derive(Debug, Clone)]
enum Instance {
    /// A module script backed by a file that is not an `init` module.
    File(PathBuf),
    /// A folder, or a module script backed by an `init` module in it.
    Folder(PathBuf),
}

#[derive(Deserialize)]
struct ProjectTree {
    #[serde(rename = "$path")]
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Project {
    tree: ProjectTree,
}

/// Resolves instance steps, starting from the module at `source`, to the file
/// the require loads.
pub(crate) fn resolve_steps(
    steps: &[InstanceStep],
    source: &Path,
    resources: &Resources,
) -> Result<PathBuf, DarkluaError> {
    let source = utils::normalize_path(source);
    let mut steps = steps.iter();

    if steps.next() != Some(&InstanceStep::Script) {
        return Err(DarkluaError::custom(
            "instance path must start from `script`",
        ));
    }

    let mut current = if is_init_module(&source) {
        Instance::Folder(parent_folder(&source))
    } else {
        Instance::File(source.clone())
    };

    for step in steps {
        current = match (step, current) {
            (InstanceStep::Script, _) => {
                return Err(DarkluaError::custom(
                    "`script` can only start an instance path",
                ))
            }
            (InstanceStep::Parent, Instance::File(file)) => Instance::Folder(parent_folder(&file)),
            (InstanceStep::Parent, Instance::Folder(folder)) => {
                Instance::Folder(parent_folder(&instance_location(&folder, resources)?))
            }
            (InstanceStep::Child(name), Instance::File(file)) => {
                return Err(DarkluaError::custom(format!(
                    "module `{}` is not an init module, so it has no child `{}`",
                    file.display(),
                    name
                )))
            }
            (InstanceStep::Child(name), Instance::Folder(folder)) => {
                find_child(&folder, name, resources)?
            }
        };
    }

    match current {
        Instance::File(file) => Ok(file),
        Instance::Folder(folder) => find_init_module(&folder, resources)?.ok_or_else(|| {
            DarkluaError::custom(format!(
                "folder `{}` has no init module to require",
                folder.display()
            ))
        }),
    }
}

fn is_init_module(path: &Path) -> bool {
    path.file_stem().and_then(|stem| stem.to_str()) == Some("init")
}

/// The folder above `path`, written without a leading `.`: require modes read
/// a path starting with `./` as relative to the requiring file, and these
/// paths are relative to the project.
fn parent_folder(path: &Path) -> PathBuf {
    utils::normalize_path(path.join(".."))
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect()
}

/// The folder whose instance `folder` is. A folder named by the `$path` of
/// its parent's project file is that parent's instance.
fn instance_location(folder: &Path, resources: &Resources) -> Result<PathBuf, DarkluaError> {
    let parent = parent_folder(folder);
    if parent != folder {
        if let Some(mapped) = project_path(&parent, resources)? {
            if mapped == utils::normalize_path(folder) {
                return instance_location(&parent, resources);
            }
        }
    }
    Ok(folder.to_path_buf())
}

/// The `tree.$path` of the project file in `folder`, if there is one.
fn project_path(folder: &Path, resources: &Resources) -> Result<Option<PathBuf>, DarkluaError> {
    let project_file = folder.join(PROJECT_FILE_NAME);
    if !resources.is_file(&project_file)? {
        return Ok(None);
    }
    let content = resources.get(&project_file)?;
    let project: Project = serde_json::from_str(&content).map_err(|err| {
        DarkluaError::custom(format!(
            "unable to read project file `{}`: {}",
            project_file.display(),
            err
        ))
    })?;
    Ok(project
        .tree
        .path
        .map(|path| utils::normalize_path(folder.join(path))))
}

fn mapped_folder(folder: PathBuf, resources: &Resources) -> Result<PathBuf, DarkluaError> {
    match project_path(&folder, resources)? {
        Some(mapped) if resources.is_directory(&mapped)? => mapped_folder(mapped, resources),
        Some(mapped) => Ok(mapped),
        None => Ok(folder),
    }
}

fn find_child(folder: &Path, name: &str, resources: &Resources) -> Result<Instance, DarkluaError> {
    for extension in ["luau", "lua"] {
        let file = folder.join(format!("{}.{}", name, extension));
        if resources.is_file(&file)? && !is_init_module(&file) {
            return Ok(Instance::File(file));
        }
    }

    let child_folder = folder.join(name);
    if resources.is_directory(&child_folder)? {
        let mapped = mapped_folder(child_folder, resources)?;
        return Ok(if resources.is_directory(&mapped)? {
            Instance::Folder(mapped)
        } else {
            Instance::File(mapped)
        });
    }

    Err(DarkluaError::custom(format!(
        "no child `{}` in `{}`",
        name,
        folder.display()
    )))
}

fn find_init_module(folder: &Path, resources: &Resources) -> Result<Option<PathBuf>, DarkluaError> {
    for extension in ["luau", "lua"] {
        let file = folder.join(format!("init.{}", extension));
        if resources.is_file(&file)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// Writes instance steps back as an expression rooted at `script`, naming
/// children with `FindFirstChild` so a child called `Parent` stays a child.
pub(crate) fn steps_to_expression(steps: &[InstanceStep]) -> Option<Expression> {
    let mut steps = steps.iter();
    if steps.next() != Some(&InstanceStep::Script) {
        return None;
    }
    let mut prefix = Prefix::from_name(SCRIPT_IDENTIFIER);
    for step in steps {
        prefix = match step {
            InstanceStep::Script => return None,
            InstanceStep::Parent => FieldExpression::new(prefix, PARENT_PROPERTY).into(),
            InstanceStep::Child(name) => FunctionCall::from_prefix(prefix)
                .with_method("FindFirstChild")
                .with_argument(StringExpression::from_value(name.as_str()))
                .into(),
        };
    }
    Some(prefix.into())
}

/// Collects the names assigned to anywhere in a block (`name = value` or a
/// compound assignment), which can therefore never be treated as aliases.
#[derive(Debug, Default)]
pub(crate) struct ReassignedNames {
    names: HashSet<String>,
}

impl ReassignedNames {
    pub(crate) fn into_names(self) -> HashSet<String> {
        self.names
    }
}

impl NodeProcessor for ReassignedNames {
    fn process_assign_statement(&mut self, statement: &mut AssignStatement) {
        for variable in statement.iter_variables() {
            if let Variable::Identifier(identifier) = variable {
                self.names.insert(identifier.get_name().to_owned());
            }
        }
    }

    fn process_compound_assign_statement(&mut self, statement: &mut CompoundAssignStatement) {
        if let Variable::Identifier(identifier) = statement.get_variable() {
            self.names.insert(identifier.get_name().to_owned());
        }
    }
}

/// Counts every use of a name, in expressions and as a type namespace.
#[derive(Debug, Default)]
struct NameUses {
    counts: HashMap<String, usize>,
}

impl NameUses {
    fn count(&self, name: &str) -> usize {
        self.counts.get(name).copied().unwrap_or(0)
    }
}

impl NodeProcessor for NameUses {
    fn process_variable_expression(&mut self, identifier: &mut Identifier) {
        *self
            .counts
            .entry(identifier.get_name().clone())
            .or_default() += 1;
    }

    fn process_type_field(&mut self, type_field: &mut TypeField) {
        *self
            .counts
            .entry(type_field.get_namespace().get_name().clone())
            .or_default() += 1;
    }
}

/// Removes the top-level aliases (`local Packages = script.Parent`) that
/// nothing uses any more once their requires were converted. A leftover alias
/// would still index `script` when the module loads, which fails wherever
/// `script` does not exist.
///
/// Uses are counted by name over the whole file, so an alias is kept whenever
/// anything with its name is still referenced.
pub(crate) fn remove_unused_aliases(block: &mut Block, reassigned: &HashSet<String>) {
    loop {
        let mut uses = NameUses::default();
        DefaultVisitor::visit_block(block, &mut uses);

        let mut aliases = RobloxAliases::new(reassigned.clone());
        aliases.push();
        let mut removed_any = false;

        block.filter_statements(|statement| {
            match statement {
                Statement::LocalAssign(assign) => {
                    let single_value = assign.variables_len() == 1 && assign.values_len() == 1;
                    for (index, variable) in assign.iter_variables().enumerate() {
                        let name = variable.get_name();
                        let value = if single_value {
                            assign.iter_values().nth(index)
                        } else {
                            None
                        };
                        let is_alias = !reassigned.contains(name)
                            && value
                                .map(|value| steps_from_expression(value, &aliases).is_ok())
                                .unwrap_or(false);
                        aliases.insert_local(name, value);

                        if is_alias && uses.count(name) == 0 {
                            removed_any = true;
                            return false;
                        }
                    }
                }
                Statement::LocalFunction(function) => {
                    aliases.insert_other(function.get_identifier().get_name());
                }
                _ => {}
            }
            true
        });

        if !removed_any {
            break;
        }
    }
}
