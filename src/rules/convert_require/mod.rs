mod instance_path;
mod roblox_index_style;
mod roblox_require_mode;
mod roblox_require_resolver;
mod rojo_sourcemap;

use serde::{Deserialize, Serialize};

use crate::frontend::DarkluaResult;
use crate::nodes::{Arguments, Block, Expression, FunctionAssignment, FunctionCall};
use crate::process::{
    DefaultVisitor, IdentifierTracker, NodeProcessor, NodeVisitor, Scope, ScopeVisitor,
};
use crate::rules::require::is_require_call;
use crate::rules::{
    Context, RuleConfiguration, RuleConfigurationError, RuleMetadata, RuleProperties,
};
use crate::DarkluaError;

use instance_path::InstancePath;
pub use roblox_index_style::RobloxIndexStyle;
pub(crate) use roblox_require_mode::parse_roblox;
pub use roblox_require_mode::RobloxRequireMode;
use roblox_require_resolver::{
    remove_unused_aliases, steps_from_require_call, steps_to_expression, ReassignedNames,
    RobloxAliases,
};

use super::{verify_required_properties, PathRequireMode, Rule, RuleProcessResult};
use crate::rules::require::LuauRequireMode;

use std::ffi::OsStr;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// A representation of how require calls are handled and transformed.
pub trait RequireModeLike {
    /// Parses the function to call to check for a `require` call.
    ///
    /// Returns the singular require mode used within the `require` call.
    fn find_require(
        &self,
        call: &FunctionCall,
        context: &Context,
    ) -> DarkluaResult<Option<(PathBuf, SingularRequireMode)>>;
    fn generate_require<T: RequireModeLike>(
        &self,
        path: &Path,
        current_mode: &T,
        context: &Context,
    ) -> DarkluaResult<Option<Arguments>>;
    fn is_module_folder_name(&self, path: &Path) -> DarkluaResult<bool>;
    fn initialize(&mut self, context: &Context) -> DarkluaResult<()>;
}

/// A representation of how require calls are handled and transformed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "name")]
pub enum SingularRequireMode {
    /// Handles requires using file system paths
    Path(PathRequireMode),
    /// Handles requires using Luau module paths
    Luau(LuauRequireMode),
    /// Handles requires using Roblox's instance-based require system
    Roblox(RobloxRequireMode),
}

impl Default for SingularRequireMode {
    fn default() -> Self {
        Self::Path(Default::default())
    }
}

impl From<PathRequireMode> for SingularRequireMode {
    fn from(value: PathRequireMode) -> Self {
        Self::Path(value)
    }
}
impl From<LuauRequireMode> for SingularRequireMode {
    fn from(value: LuauRequireMode) -> Self {
        Self::Luau(value)
    }
}
impl From<RobloxRequireMode> for SingularRequireMode {
    fn from(value: RobloxRequireMode) -> Self {
        Self::Roblox(value)
    }
}

impl RequireModeLike for SingularRequireMode {
    fn find_require(
        &self,
        call: &FunctionCall,
        context: &Context,
    ) -> DarkluaResult<Option<(PathBuf, SingularRequireMode)>> {
        match self {
            SingularRequireMode::Path(path_mode) => path_mode.find_require(call, context),
            SingularRequireMode::Luau(luau_mode) => luau_mode.find_require(call, context),
            SingularRequireMode::Roblox(roblox_mode) => roblox_mode.find_require(call, context),
        }
    }

    fn generate_require<T: RequireModeLike>(
        &self,
        path: &Path,
        current_mode: &T,
        context: &Context,
    ) -> DarkluaResult<Option<Arguments>> {
        match self {
            SingularRequireMode::Path(path_mode) => {
                path_mode.generate_require(path, current_mode, context)
            }
            SingularRequireMode::Luau(luau_mode) => {
                luau_mode.generate_require(path, current_mode, context)
            }
            SingularRequireMode::Roblox(roblox_mode) => {
                roblox_mode.generate_require(path, current_mode, context)
            }
        }
    }

    fn is_module_folder_name(&self, path: &Path) -> DarkluaResult<bool> {
        match self {
            SingularRequireMode::Path(path_mode) => path_mode.is_module_folder_name(path),
            SingularRequireMode::Luau(luau_mode) => luau_mode.is_module_folder_name(path),
            SingularRequireMode::Roblox(roblox_mode) => roblox_mode.is_module_folder_name(path),
        }
    }

    fn initialize(&mut self, context: &Context) -> DarkluaResult<()> {
        match self {
            SingularRequireMode::Roblox(roblox_mode) => roblox_mode.initialize(context),
            SingularRequireMode::Path(path_mode) => path_mode.initialize(context),
            SingularRequireMode::Luau(luau_mode) => luau_mode.initialize(context),
        }
    }
}

impl FromStr for SingularRequireMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "path" => Self::Path(Default::default()),
            "luau" => Self::Luau(Default::default()),
            "roblox" => Self::Roblox(Default::default()),
            _ => return Err(format!("invalid require mode name `{}`", s)),
        })
    }
}

/// A representation of how require calls are handled and transformed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum RequireMode {
    Single(SingularRequireMode),
    Hybrid(Vec<SingularRequireMode>),
}

impl RequireMode {
    /// Whether Roblox instance requires are among the requires this mode reads.
    fn reads_roblox(&self) -> bool {
        match self {
            RequireMode::Single(mode) => matches!(mode, SingularRequireMode::Roblox(_)),
            RequireMode::Hybrid(modes) => modes
                .iter()
                .any(|mode| matches!(mode, SingularRequireMode::Roblox(_))),
        }
    }
}

impl Default for RequireMode {
    fn default() -> Self {
        Self::Single(Default::default())
    }
}

impl FromStr for RequireMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "path" => Self::Single(SingularRequireMode::Path(Default::default())),
            "luau" => Self::Single(SingularRequireMode::Luau(Default::default())),
            "roblox" => Self::Single(SingularRequireMode::Roblox(Default::default())),
            "hybrid" => Self::Hybrid(vec![
                SingularRequireMode::Path(Default::default()),
                SingularRequireMode::Luau(Default::default()),
                SingularRequireMode::Roblox(Default::default()),
            ]),
            _ => return Err(format!("invalid require mode name `{}`", s)),
        })
    }
}

impl From<PathRequireMode> for RequireMode {
    fn from(value: PathRequireMode) -> Self {
        Self::Single(value.into())
    }
}
impl From<LuauRequireMode> for RequireMode {
    fn from(value: LuauRequireMode) -> Self {
        Self::Single(value.into())
    }
}
impl From<RobloxRequireMode> for RequireMode {
    fn from(value: RobloxRequireMode) -> Self {
        Self::Single(value.into())
    }
}
impl<T: Into<SingularRequireMode>> From<Vec<T>> for RequireMode {
    fn from(value: Vec<T>) -> Self {
        Self::Hybrid(value.into_iter().map(Into::into).collect())
    }
}

impl RequireModeLike for RequireMode {
    fn find_require(
        &self,
        call: &FunctionCall,
        context: &Context,
    ) -> DarkluaResult<Option<(PathBuf, SingularRequireMode)>> {
        match self {
            RequireMode::Single(singular_require_mode) => {
                singular_require_mode.find_require(call, context)
            }
            RequireMode::Hybrid(singular_require_modes) => {
                for mode in singular_require_modes {
                    match mode.find_require(call, context) {
                        Ok(Some(x)) => return Ok(Some(x)),
                        x => println!("nooo: {x:?}"),
                    }
                }

                Err(DarkluaError::custom("unable to find valid require"))?
            }
        }
    }

    fn generate_require<T: RequireModeLike>(
        &self,
        path: &Path,
        current_mode: &T,
        context: &Context,
    ) -> DarkluaResult<Option<Arguments>> {
        match self {
            RequireMode::Single(singular_require_mode) => {
                singular_require_mode.generate_require(path, current_mode, context)
            }
            RequireMode::Hybrid(singular_require_modes) => {
                for mode in singular_require_modes {
                    if let Ok(Some(x)) = mode.generate_require(path, current_mode, context) {
                        return Ok(Some(x));
                    }
                }

                Err(DarkluaError::custom("unable to find valid require"))?
            }
        }
    }

    fn is_module_folder_name(&self, path: &Path) -> DarkluaResult<bool> {
        match self {
            RequireMode::Single(singular_require_mode) => {
                singular_require_mode.is_module_folder_name(path)
            }
            RequireMode::Hybrid(_singular_require_modes) => Err(DarkluaError::custom(
                "cannot get module folder name of hybrid",
            )),
        }
    }

    fn initialize(&mut self, context: &Context) -> DarkluaResult<()> {
        match self {
            RequireMode::Single(singular_require_mode) => singular_require_mode.initialize(context),
            RequireMode::Hybrid(singular_require_modes) => {
                for mode in singular_require_modes {
                    mode.initialize(context)?;
                }

                Ok(())
            }
        }
    }
}

/// The scope of a require conversion: the identifiers in use (so a local
/// named `require` is respected) and the locals holding an instance path.
#[derive(Debug, Clone, Default)]
struct RequireScope {
    identifiers: IdentifierTracker,
    aliases: RobloxAliases,
}

impl Scope for RequireScope {
    fn push(&mut self) {
        self.identifiers.push();
        self.aliases.push();
    }

    fn pop(&mut self) {
        self.identifiers.pop();
        self.aliases.pop();
    }

    fn insert(&mut self, identifier: &mut String) {
        self.aliases.insert_other(identifier);
        self.identifiers.insert(identifier);
    }

    fn insert_self(&mut self) {
        self.aliases.insert_other("self");
        self.identifiers.insert_self();
    }

    fn insert_local(&mut self, identifier: &mut String, value: Option<&mut Expression>) {
        let value = value.map(|value| &*value);
        self.aliases.insert_local(identifier, value);
        self.identifiers.insert_local(identifier, None);
    }

    fn insert_local_function(&mut self, function: &mut FunctionAssignment) {
        let name = function.mutate_identifier().get_name().to_owned();
        self.aliases.insert_other(&name);
        self.identifiers.insert_local_function(function);
    }
}

#[derive(Debug, Clone)]
struct RequireConverter<'a> {
    scope: RequireScope,
    current: RequireMode,
    target: SingularRequireMode,
    strict: bool,
    errors: Vec<String>,
    context: &'a Context<'a, 'a, 'a>,
}

impl Deref for RequireConverter<'_> {
    type Target = RequireScope;

    fn deref(&self) -> &Self::Target {
        &self.scope
    }
}

impl DerefMut for RequireConverter<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.scope
    }
}

impl<'a> RequireConverter<'a> {
    fn new(
        current: RequireMode,
        target: SingularRequireMode,
        strict: bool,
        aliases: RobloxAliases,
        context: &'a Context,
    ) -> Self {
        Self {
            scope: RequireScope {
                identifiers: IdentifierTracker::new(),
                aliases,
            },
            current,
            target,
            strict,
            errors: Vec::new(),
            context,
        }
    }

    /// A copy of the call with any local alias in its argument expanded to
    /// the instance path it holds, so `require(Packages.Module)` reads as
    /// `require(script.Parent:FindFirstChild('Module'))`.
    fn expand_aliases(&self, call: &FunctionCall) -> Option<FunctionCall> {
        let steps = steps_from_require_call(call, &self.scope.aliases).ok()?;
        let expression = steps_to_expression(&steps)?;
        let mut expanded = call.clone();
        expanded.set_arguments(Arguments::default().with_argument(expression));
        Some(expanded)
    }

    fn try_require_conversion(&mut self, call: &mut FunctionCall) -> DarkluaResult<()> {
        let expanded = self.expand_aliases(call);
        let found = self
            .current
            .find_require(expanded.as_ref().unwrap_or(call), self.context)?;

        if let Some((mut require_path, require_mode)) = found {
            log::trace!("found require path `{}`", require_path.display());

            let file_loader = self
                .context
                .loaders()
                .get_loader(&require_path)
                .to_internal_loader();

            if file_loader.outputs_lua()
                && !matches!(
                    require_path.extension().and_then(OsStr::to_str),
                    Some("lua") | Some("luau")
                )
            {
                require_path.set_extension(self.context.preferred_lua_extension());
            }

            match self
                .target
                .generate_require(&require_path, &require_mode, self.context)?
            {
                Some(new_arguments) => call.set_arguments(new_arguments),
                None if self.strict => {
                    return Err(DarkluaError::custom(format!(
                        "unable to generate a require for `{}`",
                        require_path.display()
                    )))
                }
                None => {}
            }
        } else if self.strict && !has_string_argument(call) {
            return Err(DarkluaError::custom(
                "require argument cannot be resolved statically",
            ));
        }
        Ok(())
    }
}

fn has_string_argument(call: &FunctionCall) -> bool {
    match call.get_arguments() {
        Arguments::String(_) => true,
        Arguments::Tuple(tuple) => {
            matches!(tuple.iter_values().next(), Some(Expression::String(_)))
        }
        Arguments::Table(_) => false,
    }
}

impl NodeProcessor for RequireConverter<'_> {
    fn process_function_call(&mut self, call: &mut FunctionCall) {
        if is_require_call(call, &self.scope.identifiers) {
            match self.try_require_conversion(call) {
                Ok(()) => {}
                Err(err) => {
                    if self.strict {
                        self.errors.push(err.to_string());
                    } else {
                        log::warn!("{}", err);
                    }
                }
            }
        }
    }
}

pub const CONVERT_REQUIRE_RULE_NAME: &str = "convert_require";

/// A rule that converts require calls between environments
#[derive(Debug, PartialEq, Eq)]
pub struct ConvertRequire {
    metadata: RuleMetadata,
    current: RequireMode,
    target: SingularRequireMode,
    strict: bool,
}

impl Default for ConvertRequire {
    fn default() -> Self {
        Self {
            metadata: RuleMetadata::default(),
            current: RequireMode::Single(SingularRequireMode::Path(Default::default())),
            target: SingularRequireMode::Roblox(Default::default()),
            strict: false,
        }
    }
}

impl Rule for ConvertRequire {
    fn process(&self, block: &mut Block, context: &Context) -> RuleProcessResult {
        let mut current_mode = self.current.clone();
        current_mode
            .initialize(context)
            .map_err(|err| err.to_string())?;

        let mut target_mode = self.target.clone();
        target_mode
            .initialize(context)
            .map_err(|err| err.to_string())?;

        let mut reassigned = ReassignedNames::default();
        DefaultVisitor::visit_block(block, &mut reassigned);
        let reassigned = reassigned.into_names();
        let aliases = RobloxAliases::new(reassigned.clone());

        let mut processor =
            RequireConverter::new(current_mode, target_mode, self.strict, aliases, context);
        ScopeVisitor::visit_block(block, &mut processor);

        if self.current.reads_roblox() && !matches!(self.target, SingularRequireMode::Roblox(_)) {
            remove_unused_aliases(block, &reassigned);
        }

        if processor.errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "unable to convert {} require(s) in `{}`:\n- {}",
                processor.errors.len(),
                context.current_path().display(),
                processor.errors.join("\n- ")
            ))
        }
    }
}

impl RuleConfiguration for ConvertRequire {
    fn configure(&mut self, properties: RuleProperties) -> Result<(), RuleConfigurationError> {
        verify_required_properties(&properties, &["current", "target"])?;

        for (key, value) in properties {
            match key.as_str() {
                "current" => {
                    self.current = value.expect_require_mode(&key)?;
                }
                "target" => {
                    self.target = match value.expect_require_mode(&key)? {
                        RequireMode::Single(singular_require_mode) => singular_require_mode,
                        RequireMode::Hybrid(_) => Err(RuleConfigurationError::UnexpectedValue {
                            property: String::from("target"),
                            message: String::from("target can only be a singular require mode"),
                        })?,
                    };
                }
                "strict" => {
                    self.strict = value.expect_bool(&key)?;
                }
                _ => return Err(RuleConfigurationError::UnexpectedProperty(key)),
            }
        }

        Ok(())
    }

    fn get_name(&self) -> &'static str {
        CONVERT_REQUIRE_RULE_NAME
    }

    fn serialize_to_properties(&self) -> RuleProperties {
        RuleProperties::new()
    }

    fn set_metadata(&mut self, metadata: RuleMetadata) {
        self.metadata = metadata;
    }

    fn metadata(&self) -> &RuleMetadata {
        &self.metadata
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::rules::Rule;

    use insta::assert_json_snapshot;

    fn new_rule() -> ConvertRequire {
        ConvertRequire::default()
    }

    #[test]
    fn serialize_default_rule() {
        let rule: Box<dyn Rule> = Box::new(new_rule());

        assert_json_snapshot!("default_convert_require", rule);
    }

    #[test]
    fn configure_with_invalid_require_mode_error() {
        let result = json5::from_str::<Box<dyn Rule>>(
            r#"{
            rule: 'convert_require',
            current: 'path',
            target: 'rblox',
        }"#,
        );
        insta::assert_snapshot!(
            result.unwrap_err().to_string(),
            @"unexpected value for field 'target': invalid require mode name `rblox` at line 1 column 1"
        );
    }

    #[test]
    fn configure_with_extra_field_error() {
        let result = json5::from_str::<Box<dyn Rule>>(
            r#"{
            rule: 'convert_require',
            current: 'path',
            target: 'path',
            prop: "something",
        }"#,
        );
        insta::assert_snapshot!(result.unwrap_err().to_string(), @"unexpected field 'prop' at line 1 column 1");
    }
}
