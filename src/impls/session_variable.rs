//! What a statement reads of the session, answered from the deployment or by
//! the replica itself.
//!
//! The role keywords become the names the deployment and `with_acting_role`
//! give, or a reading of the function `with_runtime_role_function` names, and
//! so does `current_setting('role')`, the role a request selected with `SET
//! ROLE`. A custom setting becomes the call a mapping pairs it with,
//! read only the way the deployment declares it, and refused in either
//! direction otherwise. One of PostgreSQL's own settings becomes the literal
//! the replica answers it with, or is refused when the replica has no faithful
//! answer.

use core::{fmt, ops::ControlFlow};

use sql_traits::{
    structs::{
        Deployment, JsonField, RowField, SessionSetting, SetPacking, SettingContent,
        SettingPresence, SettingValue,
    },
    traits::DatabaseLike,
    utils::walk::{Walk, walk_expressions, walk_mut},
};
use sqlparser::ast::{
    AccessExpr, BinaryOperator, CaseWhen, CastKind, DataType, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentList, FunctionArguments, Ident, InTarget, ObjectName, Query,
    Select, SelectItem, SetExpr, Subscript, TableAlias, TableFactor, TableWithJoins, Value,
    ValueWithSpan, WildcardAdditionalOptions, helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expr_helpers::{case_when, is_not_null},
        function_helpers::{
            number_literal, simple_function_expr, single_quoted_literal, string_literal,
        },
        query_builder::{
            from_relation, make_query, make_simple_select, single_expr_query, table_function_factor,
        },
        translator_impls::expr::raised_error,
        type_kind::{TypeKind, written_type},
    },
    options::Pg2SqliteOptions,
    traits::SessionVariableMapping,
};

/// The lower-cased last part of a function's name.
#[must_use]
pub(crate) fn function_name_lower(name: &ObjectName) -> String {
    name.0.last().and_then(|part| part.as_ident()).map_or_else(
        || name.to_string().to_ascii_lowercase(),
        |ident| ident.value.to_ascii_lowercase(),
    )
}

/// The setting a `current_setting` call names, when it names one literally.
#[must_use]
fn setting_name(args: &FunctionArguments) -> Option<String> {
    let FunctionArguments::List(FunctionArgumentList { args, .. }) = args else {
        return None;
    };
    args.first().and_then(|arg| {
        match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
            | FunctionArg::Named { arg: FunctionArgExpr::Expr(expr), .. } => {
                single_quoted_literal(setting_operand(expr)).map(ToString::to_string)
            }
            _ => None,
        }
    })
}

/// What a statement reads of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionRead {
    /// `current_setting(name[, missing_ok])` of a custom setting, whose
    /// dotted name the deployment declares.
    Setting(String),
    /// `current_setting(name[, missing_ok])` of one of PostgreSQL's own
    /// settings other than `role`, whose name has no dot.
    ServerSetting(String),
    /// `current_setting('role'[, missing_ok])`, the role the request selected
    /// with `SET ROLE`, which a `SECURITY DEFINER` body reads unchanged.
    SelectedRole,
    /// `current_user`, `current_role` or `user`, as written.
    ActingRole(&'static str),
    /// `session_user`.
    LoginRole,
}

/// What a call named `name` reads of the session.
///
/// A role keyword takes no argument list, since PostgreSQL refuses
/// `current_user()`, so a call with one is some other function.
#[must_use]
pub(crate) fn session_read_of(name: &str, args: &FunctionArguments) -> Option<SessionRead> {
    let keyword = matches!(args, FunctionArguments::None);
    match name {
        "current_user" if keyword => Some(SessionRead::ActingRole("current_user")),
        "current_role" if keyword => Some(SessionRead::ActingRole("current_role")),
        "user" if keyword => Some(SessionRead::ActingRole("user")),
        "session_user" if keyword => Some(SessionRead::LoginRole),
        "current_setting" => {
            setting_name(args).map(|name| {
                if name.contains('.') {
                    SessionRead::Setting(name)
                } else if name.eq_ignore_ascii_case("role") {
                    SessionRead::SelectedRole
                } else {
                    SessionRead::ServerSetting(name)
                }
            })
        }
        _ => None,
    }
}

/// What a function node reads of the session.
#[must_use]
pub(crate) fn session_read_of_function(func: &Function) -> Option<SessionRead> {
    session_read_of(&function_name_lower(&func.name), &func.args)
}

/// What `expr` reads of the session.
#[must_use]
pub(crate) fn session_read(expr: &Expr) -> Option<SessionRead> {
    match expr {
        Expr::Function(func) => session_read_of_function(func),
        _ => None,
    }
}

/// The deployment a reading of `reading` needs.
fn deployment<'o>(
    options: &'o Pg2SqliteOptions,
    reading: &dyn fmt::Display,
) -> Result<&'o Deployment, Error> {
    options
        .get_deployment()
        .ok_or_else(|| Error::DeploymentRequired { reading: reading.to_string() })
}

/// The acting role in force and the deployment declaring it among its acting
/// roles.
///
/// # Errors
///
/// Refuses, under a runtime role function, what reads one role where every
/// acting role is served, since each of them may read it differently.
fn acting_role_in_deployment(
    options: &Pg2SqliteOptions,
) -> Result<Option<(&str, &Deployment)>, Error> {
    let Some(role) = options.role_in_force() else {
        return match options.get_runtime_role_function() {
            Some(function) => {
                Err(Error::forward_refusal(format!(
                    "This statement holds something each acting role may read differently, and \
                     it has no form that chooses by the role {function}() answers for a \
                     connection."
                )))
            }
            None => Ok(None),
        };
    };
    let deployment = deployment(options, &format_args!("with_acting_role('{role}')"))?;
    if deployment.acting_roles().any(|declared| declared == role) {
        Ok(Some((role, deployment)))
    } else {
        Err(Error::ActingRoleNotDeclared {
            role: role.to_string(),
            declared: deployment.acting_roles().collect::<Vec<_>>().join(", "),
        })
    }
}

/// Refuses a runtime role function named without a deployment declaring the
/// roles it answers, or beside one acting role.
pub(crate) fn check_runtime_role(options: &Pg2SqliteOptions) -> Result<(), Error> {
    let Some(function) = options.get_runtime_role_function() else { return Ok(()) };
    deployment(options, &format_args!("with_runtime_role_function('{function}')"))?;
    match options.get_acting_role() {
        Some(role) => Err(runtime_role_beside(function, role)),
        None => Ok(()),
    }
}

/// The refusal of naming the acting role `role` beside the runtime role
/// function `function`.
pub(crate) fn runtime_role_beside(function: &str, role: &str) -> Error {
    Error::forward_refusal(format!(
        "with_runtime_role_function('{function}') translates for every acting role of the \
         deployment, and the translation names the one role '{role}'. Name either the function \
         or the role."
    ))
}

/// Refuses the translated `node`, which `place` names, when it calls the
/// runtime role function, since SQLite takes no function answering
/// differently from one connection to the next in an index or a generated
/// column.
pub(crate) fn reject_runtime_role<N: Walk>(
    node: &N,
    place: &dyn fmt::Display,
    options: &Pg2SqliteOptions,
) -> Result<(), Error> {
    let Some(role_function) = options.get_runtime_role_function() else { return Ok(()) };
    let calls = walk_expressions(node, |expr| {
        match expr {
            Expr::Function(call)
                if function_name_lower(&call.name).eq_ignore_ascii_case(role_function) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    });
    if calls.is_break() {
        return Err(Error::forward_refusal(format!(
            "{place} reads the acting role, which {role_function}() answers for each connection, \
             and SQLite computes an index and a generated column alike for every connection. \
             Store the role in a column, or check it in a policy or a trigger."
        )));
    }
    Ok(())
}

/// Refuses a deployment naming a role `schema` does not declare, the login
/// role first.
fn resolve_roles<DB: sql_traits::traits::DatabaseLike>(
    deployment: &Deployment,
    schema: &DB,
) -> Result<(), Error> {
    match core::iter::once(deployment.login_role())
        .chain(deployment.acting_roles())
        .find(|role| schema.role(role).is_none())
    {
        Some(role) => Err(Error::DeploymentRoleNotDeclared { role: role.to_string() }),
        None => Ok(()),
    }
}

/// The deployment's acting roles, in declaration order.
///
/// # Errors
///
/// Refuses options naming no deployment and a role `schema` does not declare.
pub(crate) fn declared_roles<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &Pg2SqliteOptions,
) -> Result<Vec<&'s <DB as DatabaseLike>::Role>, Error> {
    let deployment = deployment(options, &"with_runtime_role_function(...)")?;
    resolve_roles(deployment, schema)?;
    Ok(deployment.acting_roles().filter_map(|role| schema.role(role)).collect())
}

/// Every acting role the replica serves, the ones a runtime role function
/// answers or the one the options name, none without either.
///
/// # Errors
///
/// As [`declared_roles`] and [`acting_role`].
pub(crate) fn served_roles<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &Pg2SqliteOptions,
) -> Result<Vec<&'s <DB as DatabaseLike>::Role>, Error> {
    if options.get_runtime_role_function().is_some() {
        return declared_roles(schema, options);
    }
    Ok(acting_role(schema, options)?.into_iter().collect())
}

/// The first of the [`served_roles`], for what holds for all of them or for a
/// translation serving any.
///
/// # Errors
///
/// As [`served_roles`].
pub(crate) fn first_served<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<&'s <DB as DatabaseLike>::Role>, Error> {
    if options.role_in_force().is_some() || options.get_runtime_role_function().is_none() {
        return acting_role(schema, options);
    }
    let deployment = deployment(options, &"with_runtime_role_function(...)")?;
    resolve_roles(deployment, schema)?;
    Ok(deployment.acting_roles().find_map(|role| schema.role(role)))
}

/// The acting role in force, declared in `schema`.
///
/// # Errors
///
/// As [`acting_role_and_deployment`].
pub(crate) fn acting_role<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<&'s <DB as DatabaseLike>::Role>, Error> {
    Ok(acting_role_and_deployment(schema, options)?.map(|(role, _)| role))
}

/// The acting role in force, declared in `schema`, and the deployment
/// declaring it among its acting roles.
///
/// # Errors
///
/// Refuses a role the deployment or `schema` does not declare, and fails
/// where a translation serving every acting role settles for none.
pub(crate) fn acting_role_and_deployment<'s, 'o, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &'o Pg2SqliteOptions,
) -> Result<Option<(&'s <DB as DatabaseLike>::Role, &'o Deployment)>, Error> {
    let Some((role, deployment)) = acting_role_in_deployment(options)? else { return Ok(None) };
    resolve_roles(deployment, schema)?;
    Ok(schema.role(role).map(|role| (role, deployment)))
}

/// The deployment declaring the acting roles, `reading` being what reads the
/// one a request acts as.
fn answering_deployment(
    options: &Pg2SqliteOptions,
    reading: impl FnOnce() -> String,
) -> Result<&Deployment, Error> {
    if options.get_runtime_role_function().is_some() {
        return deployment(options, &"with_runtime_role_function(...)");
    }
    match acting_role_in_deployment(options)? {
        Some((_, deployment)) => Ok(deployment),
        None => Err(Error::ActingRoleRequired { reading: reading() }),
    }
}

/// The deployment whose acting roles a request selects with `SET ROLE`,
/// `context` saying where the statement reads the one selected.
///
/// A request acting as its login role may never run `SET ROLE`, and then
/// PostgreSQL answers `none` where one that ran it answers the role's name,
/// so the replica has no faithful answer for that acting role.
fn selected_role<'o>(
    options: &'o Pg2SqliteOptions,
    context: &str,
) -> Result<&'o Deployment, Error> {
    let deployment = answering_deployment(options, || format!("current_setting('role'){context}"))?;
    let role = deployment.login_role();
    let acts_as_it = match options.role_in_force() {
        Some(acting) => acting == role,
        None => deployment.acting_roles().any(|acting| acting == role),
    };
    if acts_as_it {
        return Err(Error::forward_refusal(format!(
            "current_setting('role'){context} reads the role a request selected with SET ROLE, \
             and the acting role '{role}' is the login role, which a request acts as without \
             SET ROLE, when PostgreSQL answers 'none', so the SQLite replica has no faithful \
             answer for it."
        )));
    }
    Ok(deployment)
}

/// Refuses a reading of the session whose declarations are missing, short of
/// the schema check, `context` saying where the statement reads it.
pub(crate) fn check_read(
    read: &SessionRead,
    options: &Pg2SqliteOptions,
    context: &str,
) -> Result<(), Error> {
    match read {
        SessionRead::Setting(name) => setting_in(name, options, context).map(drop),
        SessionRead::ServerSetting(name) => server_setting(name, context).map(drop),
        SessionRead::SelectedRole => selected_role(options, context).map(drop),
        SessionRead::ActingRole(spelling) => {
            answering_deployment(options, || format!("{spelling}{context}")).map(drop)
        }
        SessionRead::LoginRole => {
            deployment(options, &format_args!("session_user{context}")).map(drop)
        }
    }
}

/// `name` as the text PostgreSQL answers for a role, once `schema` is checked
/// to declare the deployment's roles.
fn role_literal<DB: sql_traits::traits::DatabaseLike>(
    name: &str,
    deployment: &Deployment,
    schema: &DB,
) -> Result<Expr, Error> {
    resolve_roles(deployment, schema)?;
    Ok(string_literal(name))
}

/// What the replica answers for the acting role. Under a runtime role
/// function that is the role the function answers, and a function answering no
/// acting role of `deployment` fails the statement, since a `NULL` would let
/// a row through a predicate such as `owner IS DISTINCT FROM current_user`.
fn acting_role_answer<DB: sql_traits::traits::DatabaseLike>(
    deployment: &Deployment,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let Some(function) = options.get_runtime_role_function() else {
        return role_literal(options.role_in_force().unwrap_or_default(), deployment, schema);
    };
    resolve_roles(deployment, schema)?;
    Ok(Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(simple_function_expr(function, vec![], None))),
        conditions: deployment
            .acting_roles()
            .map(|role| CaseWhen { condition: string_literal(role), result: string_literal(role) })
            .collect(),
        else_result: Some(Box::new(raised_error(&crate::impls::role_set::no_acting_role(
            function,
        )))),
    })
}

/// What the replica answers for PostgreSQL's own setting `name`, when it has a
/// faithful answer.
///
/// SQLite runs every transaction serializable, since it serialises writers,
/// so `transaction_isolation` answers what PostgreSQL answers inside a
/// serializable transaction.
#[must_use]
pub(crate) fn server_setting_answer(name: &str) -> Option<&'static str> {
    name.eq_ignore_ascii_case("transaction_isolation").then_some("serializable")
}

/// [`server_setting_answer`], refusing a setting without one, `context`
/// saying where the statement reads it.
fn server_setting(name: &str, context: &str) -> Result<&'static str, Error> {
    server_setting_answer(name).ok_or_else(|| {
        Error::forward_refusal(format!(
            "current_setting('{name}'){context} reads one of PostgreSQL's own settings, since \
             only a dotted name is a custom setting a deployment declares, and the SQLite \
             replica has no faithful answer for it."
        ))
    })
}

/// A setting the deployment declares and a mapping pairs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Setting<'o> {
    declared: &'o SessionSetting,
    mapping: &'o SessionVariableMapping,
}

/// What a setting read as one value holds.
enum OneValue<'o> {
    /// A value of this type, the joined text for a set joined by a delimiter.
    Typed(&'o DataType),
    /// A JSON document with these fields.
    Document(&'o [JsonField]),
}

impl<'o> Setting<'o> {
    /// The setting as messages name it.
    fn pattern(self) -> String {
        format!("current_setting('{}')", self.declared.name())
    }

    /// The call the replica makes instead of reading the setting.
    fn call(self) -> Expr {
        paired_call(self.mapping)
    }

    /// What the setting holds read as one value, `cast` being the type the
    /// statement casts it to, refusing a set read other than as its joined
    /// text.
    fn one_value<DB: sql_traits::traits::DatabaseLike>(
        self,
        cast: Option<&DataType>,
        schema: &DB,
    ) -> Result<OneValue<'o>, Error> {
        match self.declared.content() {
            SettingContent::Value(value) => {
                one_value_type(&self.pattern(), value, cast, schema).map(OneValue::Typed)
            }
            SettingContent::Json(fields) => Ok(OneValue::Document(fields)),
        }
    }

    /// The element type of the set the setting joins by `written`, refusing
    /// one value, a document and another packing.
    fn delimited_set(self, written: &str) -> Result<&'o DataType, Error> {
        match self.declared.content() {
            SettingContent::Value(value) => {
                packed_set(
                    &self.pattern(),
                    value,
                    |packing| matches!(packing, SetPacking::Delimited(delimiter) if delimiter == written),
                    &format!("joined by '{written}'"),
                )
            }
            SettingContent::Json(fields) => Err(whole_document(self, fields)),
        }
    }
}

static JOINED_TEXT: DataType = DataType::Text;

/// The type `value` holds read as one value, `cast` being the type the
/// statement casts it to: the declared type of one value, or text for a set
/// joined by a delimiter, which the setting holds as that joined text. A set
/// read as another type, and a set packed as JSON, is refused.
fn one_value_type<'v, DB: sql_traits::traits::DatabaseLike>(
    pattern: &str,
    value: &'v SettingValue,
    cast: Option<&DataType>,
    schema: &DB,
) -> Result<&'v DataType, Error> {
    let packing = match value {
        SettingValue::Caller(declared)
        | SettingValue::Principal { identity: declared, .. }
        | SettingValue::Scalar(declared) => return Ok(declared),
        SettingValue::Set { packing: SetPacking::Delimited(_), .. }
            if cast.is_none_or(|cast| {
                same_postgres_type(
                    written_type(cast, schema).as_ref(),
                    written_type(&JOINED_TEXT, schema).as_ref(),
                    schema,
                )
            }) =>
        {
            return Ok(&JOINED_TEXT);
        }
        SettingValue::Set { packing, .. } => packing_description(packing),
        SettingValue::RowSet { .. } => ROWS_PACKING.to_string(),
    };
    Err(Error::SessionVariableReadAsScalar { pattern: pattern.to_string(), packing })
}

/// The element type of `value` when it is a set whose packing `wanted`
/// accepts, refusing one value and another packing, `written` saying how the
/// statement unpacks it.
fn packed_set<'v>(
    pattern: &str,
    value: &'v SettingValue,
    wanted: impl Fn(&SetPacking) -> bool,
    written: &str,
) -> Result<&'v DataType, Error> {
    match value {
        SettingValue::Set { element, packing } if wanted(packing) => Ok(element),
        SettingValue::Set { packing, .. } => {
            Err(Error::SessionVariablePackingDisagrees {
                pattern: pattern.to_string(),
                declared: packing_description(packing),
                written: written.to_string(),
            })
        }
        SettingValue::RowSet { .. } => {
            Err(Error::SessionVariablePackingDisagrees {
                pattern: pattern.to_string(),
                declared: ROWS_PACKING.to_string(),
                written: written.to_string(),
            })
        }
        SettingValue::Caller(_) | SettingValue::Principal { .. } | SettingValue::Scalar(_) => {
            Err(Error::SessionVariableReadAsSet {
                pattern: pattern.to_string(),
                written: written.to_string(),
            })
        }
    }
}

/// The fields of `value` when it is a set of rows, refusing one value and a
/// set of values.
fn row_fields<'v>(pattern: &str, value: &'v SettingValue) -> Result<&'v [RowField], Error> {
    match value {
        SettingValue::RowSet { fields } => Ok(fields),
        SettingValue::Set { packing, .. } => {
            Err(Error::SessionVariablePackingDisagrees {
                pattern: pattern.to_string(),
                declared: packing_description(packing),
                written: ROWS_PACKING.to_string(),
            })
        }
        SettingValue::Caller(_) | SettingValue::Principal { .. } | SettingValue::Scalar(_) => {
            Err(Error::SessionVariableReadAsSet {
                pattern: pattern.to_string(),
                written: ROWS_PACKING.to_string(),
            })
        }
    }
}

/// The call the replica makes instead of reading the setting.
#[must_use]
fn paired_call(mapping: &SessionVariableMapping) -> Expr {
    simple_function_expr(&mapping.sqlite_function, vec![], None)
}

/// Refuses a mapping that pairs a setting the deployment does not declare.
pub(crate) fn check_mappings(options: &Pg2SqliteOptions) -> Result<(), Error> {
    let Some(first) = options.get_session_variables().first() else { return Ok(()) };
    let deployment = deployment(
        options,
        &format_args!("the mapping of '{}' to {}()", first.setting, first.sqlite_function),
    )?;
    for mapping in options.get_session_variables() {
        if deployment.setting(&mapping.setting).is_none() {
            return Err(Error::MappedSettingNotDeclared {
                setting: mapping.setting.clone(),
                sqlite_function: mapping.sqlite_function.clone(),
            });
        }
    }
    Ok(())
}

/// The setting `name` as the deployment declares it and a mapping pairs it.
pub(crate) fn setting<'o>(name: &str, options: &'o Pg2SqliteOptions) -> Result<Setting<'o>, Error> {
    setting_in(name, options, "")
}

/// [`setting`], its refusals naming the setting followed by `context`.
fn setting_in<'o>(
    name: &str,
    options: &'o Pg2SqliteOptions,
    context: &str,
) -> Result<Setting<'o>, Error> {
    let pattern = || format!("current_setting('{name}'){context}");
    let deployment = deployment(options, &pattern())?;
    check_mappings(options)?;
    let declared = deployment
        .setting(name)
        .ok_or_else(|| Error::SessionSettingNotDeclared { pattern: pattern() })?;
    let mapping = options
        .find_session_variable(name)
        .ok_or_else(|| Error::SessionVariableMappingNotFound { pattern: pattern() })?;
    Ok(Setting { declared, mapping })
}

/// How the deployment packs a set, as messages say it.
fn packing_description(packing: &SetPacking) -> String {
    match packing {
        SetPacking::Delimited(delimiter) => format!("joined by '{delimiter}'"),
        SetPacking::JsonArray => "packed as a JSON array".to_string(),
    }
}

const ROWS_PACKING: &str = "of rows packed as a JSON array of objects";

/// Refuses reading a JSON setting as a whole.
fn whole_document(setting: Setting<'_>, fields: &[JsonField]) -> Error {
    Error::forward_refusal(format!(
        "The deployment declares {} as a JSON document whose fields are {}, and this statement \
         reads the whole document. Read a declared field with ->>.",
        setting.pattern(),
        declared_paths(fields)
    ))
}

/// The declared paths of a JSON setting, comma separated.
fn declared_paths(fields: &[JsonField]) -> String {
    fields.iter().map(|field| path_display(field.path())).collect::<Vec<_>>().join(", ")
}

/// A path as PostgreSQL spells its keys, `'a' -> 'b'`.
fn path_display(path: &[String]) -> String {
    path.iter().map(|key| format!("'{key}'")).collect::<Vec<_>>().join(" -> ")
}

/// What reading the session as one value becomes. The role a definer body
/// runs as is its owner, while the role a request selected stays the acting
/// role there. A setting reads as the text `current_setting` answers, which
/// the replica renders from the stored form its paired function answers.
pub(crate) fn translate_session_read<DB: sql_traits::traits::DatabaseLike>(
    read: &SessionRead,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    let name = match read {
        SessionRead::ActingRole(spelling) => {
            let deployment = answering_deployment(options, || (*spelling).to_string())?;
            return match options.running_as() {
                Some(owner) => role_literal(owner.name(), deployment, schema),
                None => acting_role_answer(deployment, schema, options),
            };
        }
        SessionRead::LoginRole => {
            let deployment = deployment(options, &"session_user")?;
            return role_literal(deployment.login_role(), deployment, schema);
        }
        SessionRead::SelectedRole => {
            let deployment = selected_role(options, "")?;
            return acting_role_answer(deployment, schema, options);
        }
        SessionRead::Setting(name) => name,
        SessionRead::ServerSetting(name) => return server_setting(name, "").map(string_literal),
    };
    let setting = setting(name, options)?;
    match setting.one_value(None, schema)? {
        OneValue::Typed(declared) => {
            let read = simple_function_expr("current_setting", vec![string_literal(name)], None);
            stored_text(&setting.pattern(), declared, &read, setting.call(), schema, options)
        }
        OneValue::Document(fields) => Err(whole_document(setting, fields)),
    }
}

/// The text PostgreSQL renders a value of `declared` as, from the `stored`
/// form [`stored_value`] gives it, `read` being the reading `stored` stands
/// for. The stored form of `''` renders as `''`, the text it came from.
fn stored_text<DB: sql_traits::traits::DatabaseLike>(
    pattern: &str,
    declared: &DataType,
    read: &Expr,
    stored: Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    use crate::impls::{
        bind_once::bind_once,
        translator_impls::{
            expr::boolean_text, json_value::uuid_text, uuid::is_blob_uuid_representation,
        },
    };
    match TypeKind::of(written_type(declared, schema).as_ref(), schema) {
        TypeKind::Uuid if is_blob_uuid_representation(options) => {
            let empty = stored_value(pattern, declared, string_literal(""), schema, options)?;
            bind_once("The text of a uuid setting", [read], [stored], options, |[value]| {
                let is_empty = Expr::BinaryOp {
                    left: Box::new(value.clone()),
                    op: BinaryOperator::Eq,
                    right: Box::new(empty),
                };
                case_when(is_empty, string_literal(""), Some(uuid_text(value)))
            })
        }
        TypeKind::Text | TypeKind::VarChar { .. } | TypeKind::Uuid => Ok(stored),
        TypeKind::Integer(_) => {
            Ok(Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(stored),
                data_type: DataType::Text,
                format: None,
            })
        }
        TypeKind::Boolean => {
            bind_once("The text of a boolean setting", [read], [stored], options, |[value]| {
                boolean_text(value.clone())
            })
        }
        _ => {
            Err(Error::SessionVariableTypeUnreadable {
                pattern: pattern.to_string(),
                declared: declared.to_string(),
            })
        }
    }
}

/// What `expr` becomes when it reads the session as one value, or `None` when
/// it reads nothing of the session.
pub(crate) fn translate_expr_read<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    if let Some(read) = session_read(expr) {
        return translate_session_read(&read, schema, options).map(Some);
    }
    match json_read(expr, schema, options)? {
        Some(read) => translate_json_read(&read, None, schema, options).map(Some),
        None => Ok(None),
    }
}

/// What a cast over a session reading becomes, or `None` when the inner
/// expression reads nothing of the session or reads `NULLIF(<setting>, '')`
/// of a type whose stored form of `''` [`stored_empty`] cannot tell apart.
pub(crate) fn translate_cast<DB: sql_traits::traits::DatabaseLike>(
    inner: &Expr,
    data_type: &DataType,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<Expr>, Error> {
    if let Some(read) = json_read(inner, schema, options)? {
        return translate_json_read(&read, Some(data_type), schema, options).map(Some);
    }
    let Some((name, empty_is_null)) = setting_text(inner, schema, options)? else {
        return Ok(None);
    };
    let setting = setting(&name, options)?;
    match setting.one_value(Some(data_type), schema)? {
        OneValue::Typed(declared)
            if same_postgres_type(
                written_type(declared, schema).as_ref(),
                written_type(data_type, schema).as_ref(),
                schema,
            ) =>
        {
            if !empty_is_null {
                return Ok(Some(setting.call()));
            }
            let empty = stored_empty(&setting.pattern(), declared, schema, options)?;
            Ok(empty.map(|empty| simple_function_expr("nullif", vec![setting.call(), empty], None)))
        }
        OneValue::Typed(declared) => {
            Err(Error::SessionVariableTypeDisagrees {
                pattern: setting.pattern(),
                declared: declared.to_string(),
                written: data_type.to_string(),
            })
        }
        OneValue::Document(fields) => Err(whole_document(setting, fields)),
    }
}

// ── JSON documents ──────────────────────────────────────────────────────────

/// A read of a setting's JSON document, `current_setting(name)::jsonb`
/// followed by key steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsonRead {
    /// The setting whose document is read.
    name: String,
    /// The keys, outermost first.
    path: Vec<String>,
    /// Whether the last step is `->>`, which answers text where `->` and a
    /// subscript answer `jsonb`.
    text: bool,
}

impl JsonRead {
    /// The read as messages name it.
    fn pattern(&self) -> String {
        use core::fmt::Write as _;
        let mut pattern = format!("current_setting('{}')::jsonb", self.name);
        let last = self.path.len().saturating_sub(1);
        for (index, key) in self.path.iter().enumerate() {
            let operator = if index == last && self.text { "->>" } else { "->" };
            write!(pattern, " {operator} '{key}'").expect("a String takes every write");
        }
        pattern
    }
}

/// One step down a JSON document, outermost last.
enum Step<'e> {
    Operator(&'e BinaryOperator, &'e Expr),
    Access(&'e AccessExpr),
}

/// A setting's whole document, the root every read of it starts from.
struct DocumentRoot {
    name: String,
    /// Read through `NULLIF(<setting>, '')`, which reads an empty setting as
    /// no document.
    empty_is_null: bool,
}

/// The document read `expr` spells over a setting, its steps from the
/// document outwards, or `None` when the root is no setting's document.
fn document_spine<'e, DB: sql_traits::traits::DatabaseLike>(
    expr: &'e Expr,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<(DocumentRoot, Vec<Step<'e>>)>, Error> {
    let mut steps = Vec::new();
    let mut current = expr;
    let root = loop {
        match current {
            Expr::Nested(inner) => current = inner,
            Expr::BinaryOp {
                left,
                op:
                    op @ (BinaryOperator::Arrow
                    | BinaryOperator::LongArrow
                    | BinaryOperator::HashArrow
                    | BinaryOperator::HashLongArrow),
                right,
            } => {
                steps.push(Step::Operator(op, right));
                current = left;
            }
            Expr::CompoundFieldAccess { root, access_chain } => {
                steps.extend(access_chain.iter().rev().map(Step::Access));
                current = root;
            }
            Expr::Cast { expr: inner, data_type: DataType::JSON | DataType::JSONB, .. } => {
                let Some((name, empty_is_null)) = setting_text(inner, schema, options)? else {
                    return Ok(None);
                };
                break DocumentRoot { name, empty_is_null };
            }
            _ => return Ok(None),
        }
    };
    steps.reverse();
    Ok(Some((root, steps)))
}

/// The setting `text` reads, written `current_setting(...)` or
/// `NULLIF(current_setting(...), '')`, with whether the read takes an empty
/// setting as NULL, or `None` when `text` reads no custom setting.
pub(crate) fn setting_text<DB: sql_traits::traits::DatabaseLike>(
    text: &Expr,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<(String, bool)>, Error> {
    let Expr::Function(function) = setting_operand(text) else { return Ok(None) };
    let (read, empty_is_null) =
        match crate::impls::idioms::nullif_wrapped_call(function, "current_setting") {
            Some((read, compared)) => {
                let compared = crate::impls::scope_context::bare_literals(
                    compared.clone(),
                    Some(&DataType::Text),
                    schema,
                    &crate::options::TranslationContext::new(options),
                )?;
                if single_quoted_literal(&compared) != Some("") {
                    return Ok(None);
                }
                (read, true)
            }
            None => (function, false),
        };
    let Some(SessionRead::Setting(name)) = session_read_of_function(read) else { return Ok(None) };
    Ok(Some((name, empty_is_null)))
}

/// The keys `steps` read and whether the last answers text.
fn json_path<DB: sql_traits::traits::DatabaseLike>(
    name: &str,
    steps: &[Step<'_>],
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<(Vec<String>, bool), Error> {
    let unsupported = |step: &str| {
        Error::forward_refusal(format!(
            "The statement reads the JSON setting current_setting('{name}') through {step}, and \
             a field of a declared document is read with `-> 'key'` or `['key']` for each \
             nesting level and `->> 'key'` for the last."
        ))
    };
    let mut path = Vec::with_capacity(steps.len());
    let mut text = false;
    for step in steps {
        if text {
            return Err(unsupported("a step after ->>, which answers text rather than a document"));
        }
        let normalized;
        let normalize = |expression: &Expr| {
            crate::impls::scope_context::bare_literals(
                expression.clone(),
                Some(&DataType::Text),
                schema,
                &crate::options::TranslationContext::new(options),
            )
        };
        let key = match step {
            Step::Operator(op @ (BinaryOperator::Arrow | BinaryOperator::LongArrow), right) => {
                text = matches!(op, BinaryOperator::LongArrow);
                normalized = normalize(right)?;
                single_quoted_literal(&normalized)
                    .ok_or_else(|| unsupported(&format!("{op} {right}, a step that is no key")))?
            }
            Step::Operator(op, _) => return Err(unsupported(&op.to_string())),
            Step::Access(AccessExpr::Subscript(Subscript::Index { index })) => {
                normalized = normalize(index)?;
                single_quoted_literal(&normalized).ok_or_else(|| {
                    unsupported(&format!("the subscript [{index}], a step that is no key"))
                })?
            }
            Step::Access(access) => return Err(unsupported(&access.to_string())),
        };
        path.push(key.to_string());
    }
    Ok((path, text))
}

/// The field read `expr` spells over a setting's JSON document, or `None`
/// when it reads no setting's document, reads it whole or reads it through
/// `NULLIF`.
pub(crate) fn json_read<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<JsonRead>, Error> {
    let Some((DocumentRoot { name, empty_is_null }, steps)) =
        document_spine(expr, schema, options)?
    else {
        return Ok(None);
    };
    if steps.is_empty() || empty_is_null {
        return Ok(None);
    }
    let (path, text) = json_path(&name, &steps, schema, options)?;
    Ok(Some(JsonRead { name, path, text }))
}

/// The field `path` of a JSON setting.
fn declared_field<'o>(setting: Setting<'o>, path: &[String]) -> Result<&'o JsonField, Error> {
    let SettingContent::Json(fields) = setting.declared.content() else {
        return Err(Error::forward_refusal(format!(
            "The deployment declares {} as one value rather than a JSON document, and this \
             statement reads the field {} of it.",
            setting.pattern(),
            path_display(path)
        )));
    };
    fields.iter().find(|field| field.path() == path).ok_or_else(|| {
        Error::SessionJsonFieldNotDeclared {
            pattern: setting.pattern(),
            path: path_display(path),
            declared: declared_paths(fields),
        }
    })
}

/// A SQLite JSON path naming `path`, each key quoted so that a dot in it
/// stays part of the key.
fn sqlite_json_path(pattern: &str, path: &[String]) -> Result<String, Error> {
    if let Some(key) = path.iter().find(|key| key.contains(['"', '\\'])) {
        return Err(Error::forward_refusal(format!(
            "{pattern} reads the key '{key}', and a key carrying a double quote or a backslash \
             has no SQLite JSON path spelling."
        )));
    }
    let mut sqlite = String::from("$");
    for key in path {
        sqlite.push_str(".\"");
        sqlite.push_str(key);
        sqlite.push('"');
    }
    Ok(sqlite)
}

/// `document <op> '<path>'`, SQLite's JSON operator under a full path.
fn json_operator(document: Expr, op: BinaryOperator, path: &str) -> Expr {
    Expr::BinaryOp { left: Box::new(document), op, right: Box::new(string_literal(path)) }
}

/// What a field read of a JSON setting becomes, `cast` being the type the
/// statement casts the field to.
///
/// The field is text inside the document, so its cast is kept as the rule
/// turning that text into the stored form.
pub(crate) fn translate_json_read<DB: sql_traits::traits::DatabaseLike>(
    read: &JsonRead,
    cast: Option<&DataType>,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let setting = setting(&read.name, options)?;
    let field = declared_field(setting, &read.path)?;
    let pattern = read.pattern();
    let declared = one_value_type(&pattern, field.value(), cast, schema)?;
    if !read.text {
        return Err(Error::forward_refusal(format!(
            "{pattern} answers the field as jsonb, which compares as a document rather than as \
             its value. Read the field with ->> for its last key."
        )));
    }
    let json = json_operator(
        setting.call(),
        BinaryOperator::Arrow,
        &sqlite_json_path(&pattern, &read.path)?,
    );
    let text = crate::impls::jsonb::extracted_text(json, options, &pattern)?;
    typed_reading(&pattern, declared, cast, text, schema, options)
}

/// The stored form of a text the statement reads as `declared`, `cast` being
/// the type it casts the text to, or the text itself when uncast.
fn typed_reading<DB: sql_traits::traits::DatabaseLike>(
    pattern: &str,
    declared: &DataType,
    cast: Option<&DataType>,
    text: Expr,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    match cast {
        Some(written)
            if !same_postgres_type(
                written_type(declared, schema).as_ref(),
                written_type(written, schema).as_ref(),
                schema,
            ) =>
        {
            Err(Error::SessionVariableTypeDisagrees {
                pattern: pattern.to_string(),
                declared: declared.to_string(),
                written: written.to_string(),
            })
        }
        Some(_) => stored_value(pattern, declared, text, schema, options),
        None => Ok(text),
    }
}

/// Whether `data_type` is stored as the text that renders it.
fn is_text_type<DB: sql_traits::traits::DatabaseLike>(data_type: &DataType, schema: &DB) -> bool {
    matches!(
        TypeKind::of(written_type(data_type, schema).as_ref(), schema),
        TypeKind::Text | TypeKind::VarChar { .. }
    )
}

/// How the replica stores a value of `declared` from the canonical
/// PostgreSQL rendering `text` holds, which is all the deployment promises.
pub(crate) fn stored_value<DB: sql_traits::traits::DatabaseLike>(
    pattern: &str,
    declared: &DataType,
    text: Expr,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    use crate::impls::translator_impls::uuid::{
        is_blob_uuid_representation, make_uuid_conversion_call,
    };
    match TypeKind::of(written_type(declared, schema).as_ref(), schema) {
        TypeKind::Uuid if is_blob_uuid_representation(options) => {
            Ok(make_uuid_conversion_call(text, options))
        }
        TypeKind::Text | TypeKind::VarChar { .. } | TypeKind::Uuid => Ok(text),
        TypeKind::Integer(_) => {
            Ok(Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(text),
                data_type: DataType::Integer(None),
                format: None,
            })
        }
        TypeKind::Boolean => Ok(crate::impls::translator_impls::expr::boolean_from_text(text)),
        _ => {
            Err(Error::SessionVariableTypeUnreadable {
                pattern: pattern.to_string(),
                declared: declared.to_string(),
            })
        }
    }
}

/// The stored form of `''` as `declared`, or `None` where the replica keeps
/// none apart from the values.
fn stored_empty<DB: sql_traits::traits::DatabaseLike>(
    pattern: &str,
    declared: &DataType,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<Expr>, Error> {
    if !stores_empty_apart(declared, schema) {
        return Ok(None);
    }
    stored_value(pattern, declared, string_literal(""), schema, options).map(Some)
}

/// Whether the replica stores `''` as `declared` apart from the values, an
/// integer `''` being stored as `0` and a boolean `''` raising.
pub(crate) fn stores_empty_apart<DB: sql_traits::traits::DatabaseLike>(
    declared: &DataType,
    schema: &DB,
) -> bool {
    matches!(
        TypeKind::of(written_type(declared, schema).as_ref(), schema),
        TypeKind::Text | TypeKind::VarChar { .. } | TypeKind::Uuid
    )
}

/// The SQLite expression answering what the function `mapping` pairs returns
/// while its setting holds `text`, the setting's canonical PostgreSQL
/// rendering. One value takes the form the replica stores it in, and a set or
/// a document stays the text.
#[cfg(feature = "parity")]
pub(crate) fn paired_answer<DB: sql_traits::traits::DatabaseLike>(
    mapping: &SessionVariableMapping,
    text: &str,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let setting = setting(&mapping.setting, options)?;
    let text = string_literal(text);
    match setting.declared.content() {
        SettingContent::Value(
            SettingValue::Caller(declared)
            | SettingValue::Principal { identity: declared, .. }
            | SettingValue::Scalar(declared),
        ) => stored_value(&setting.pattern(), declared, text, schema, options),
        SettingContent::Value(SettingValue::Set { .. } | SettingValue::RowSet { .. })
        | SettingContent::Json(_) => Ok(text),
    }
}

// ── sets ────────────────────────────────────────────────────────────────────

/// The elements of a set a setting holds, as a SQLite JSON array.
pub(crate) struct JsonSet<'o> {
    /// The SQLite expression answering the JSON array.
    pub(crate) array: Expr,
    /// The type of every element.
    pub(crate) element: &'o DataType,
    /// The set as messages name it.
    pub(crate) pattern: String,
}

/// The set `document` reads, when it is a setting's JSON document or a field
/// of one.
pub(crate) fn json_set<'o, DB: sql_traits::traits::DatabaseLike>(
    document: &Expr,
    schema: &DB,
    options: &'o Pg2SqliteOptions,
) -> Result<Option<JsonSet<'o>>, Error> {
    let Some((root, steps)) = document_spine(document, schema, options)? else { return Ok(None) };
    json_set_of(&root, &steps, schema, options).map(Some)
}

fn json_set_of<'o, DB: sql_traits::traits::DatabaseLike>(
    root: &DocumentRoot,
    steps: &[Step<'_>],
    schema: &DB,
    options: &'o Pg2SqliteOptions,
) -> Result<JsonSet<'o>, Error> {
    const WRITTEN: &str = "packed as a JSON array";
    let (value, array, pattern) = json_document(root, steps, schema, options)?;
    let element =
        packed_set(&pattern, value, |packing| matches!(packing, SetPacking::JsonArray), WRITTEN)?;
    Ok(JsonSet { array, element, pattern })
}

/// The value a read of `root` down `steps` names, the setting's own or a
/// field's, with the SQLite expression answering its JSON document and the
/// read as messages name it.
fn json_document<'o, DB: sql_traits::traits::DatabaseLike>(
    root: &DocumentRoot,
    steps: &[Step<'_>],
    schema: &DB,
    options: &'o Pg2SqliteOptions,
) -> Result<(&'o SettingValue, Expr, String), Error> {
    let name = root.name.as_str();
    let setting = setting(name, options)?;
    let (path, text) = json_path(name, steps, schema, options)?;
    let read = JsonRead { name: name.to_string(), path, text };
    let pattern = if read.path.is_empty() { setting.pattern() } else { read.pattern() };
    if read.text {
        return Err(Error::forward_refusal(format!(
            "{pattern} answers text, and a set is expanded from the jsonb that -> answers. Read \
             its last key with ->."
        )));
    }
    // SQLite's `json_each` raises on `''` as PostgreSQL's `::jsonb` does, so
    // the empty setting `NULLIF` reads as no document stays no document.
    let document = if root.empty_is_null {
        simple_function_expr("nullif", vec![setting.call(), string_literal("")], None)
    } else {
        setting.call()
    };
    if read.path.is_empty() {
        return match setting.declared.content() {
            SettingContent::Value(value) => Ok((value, document, pattern)),
            SettingContent::Json(fields) => Err(whole_document(setting, fields)),
        };
    }
    let field = declared_field(setting, &read.path)?;
    let array =
        json_operator(document, BinaryOperator::Arrow, &sqlite_json_path(&pattern, &read.path)?);
    Ok((field.value(), array, pattern))
}

/// The set a membership subquery expands from a setting, and the element cast
/// it writes.
struct SetSubquery<'q> {
    document: &'q Expr,
    cast: Option<&'q DataType>,
}

/// The names PostgreSQL expands a JSON array into text rows with.
fn is_array_elements_text(name: &ObjectName) -> bool {
    matches!(
        function_name_lower(name).as_str(),
        "jsonb_array_elements_text" | "json_array_elements_text"
    )
}

/// The only argument of a call, written positionally.
fn sole_argument(args: &[FunctionArg]) -> Option<&Expr> {
    match args {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))] => Some(expr),
        _ => None,
    }
}

/// The set and element cast of a subquery expanding a JSON array, written
/// `SELECT jsonb_array_elements_text(d)[::T]` or
/// `SELECT e[::T] FROM jsonb_array_elements_text(d) AS e`.
fn set_subquery(query: &Query) -> Option<SetSubquery<'_>> {
    let select = plain_select(query)?;
    let [item] = select.projection.as_slice() else { return None };
    let (SelectItem::UnnamedExpr(projected) | SelectItem::ExprWithAlias { expr: projected, .. }) =
        item
    else {
        return None;
    };
    let (element, cast) = match projected {
        Expr::Cast { expr, data_type, format: None, .. } => (expr.as_ref(), Some(data_type)),
        other => (other, None),
    };
    let document = match select.from.as_slice() {
        [] => {
            let Expr::Function(call) = element else { return None };
            let FunctionArguments::List(list) = &call.args else { return None };
            if !is_array_elements_text(&call.name) || call.over.is_some() || call.filter.is_some() {
                return None;
            }
            sole_argument(&list.args)?
        }
        [from] => {
            let (name, args, alias) = function_factor(from)?;
            if !is_array_elements_text(name) || !names_the_element(element, alias) {
                return None;
            }
            sole_argument(args)?
        }
        _ => return None,
    };
    Some(SetSubquery { document, cast })
}

/// The `SELECT` of `query` when it keeps, groups, orders and limits nothing.
fn plain_select(query: &Query) -> Option<&Select> {
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || query.fetch.is_some()
    {
        return None;
    }
    let SetExpr::Select(select) = query.body.as_ref() else { return None };
    if select.distinct.is_some()
        || select.selection.is_some()
        || select.having.is_some()
        || !matches!(&select.group_by, sqlparser::ast::GroupByExpr::Expressions(exprs, _) if exprs.is_empty())
    {
        return None;
    }
    Some(select)
}

/// The name, arguments and alias of a call `from` reads alone, joining nothing.
fn function_factor(
    from: &TableWithJoins,
) -> Option<(&ObjectName, &[FunctionArg], Option<&TableAlias>)> {
    if !from.joins.is_empty() {
        return None;
    }
    match &from.relation {
        TableFactor::Table { name, args: Some(args), alias, .. } => {
            Some((name, args.args.as_slice(), alias.as_ref()))
        }
        TableFactor::Function { name, args, alias, .. } => {
            Some((name, args.as_slice(), alias.as_ref()))
        }
        _ => None,
    }
}

/// The rows a membership subquery expands from a JSON document.
struct RowsSubquery<'q> {
    document: &'q Expr,
    /// The key and the type of each column the alias defines.
    definitions: Vec<(String, &'q DataType)>,
    /// The position in `definitions` of each column the subquery answers.
    projected: Vec<usize>,
}

/// The rows of a subquery written `SELECT * FROM jsonb_to_recordset(d) [AS]
/// r(<key> <type>, ...)`, or naming the alias's columns in place of `*`.
fn rows_subquery(query: &Query) -> Option<RowsSubquery<'_>> {
    let select = plain_select(query)?;
    let [from] = select.from.as_slice() else { return None };
    let (name, args, alias) = function_factor(from)?;
    let alias = alias?;
    if function_name_lower(name) != "jsonb_to_recordset" {
        return None;
    }
    let definitions = alias
        .columns
        .iter()
        .map(|column| Some((folded(&column.name), column.data_type.as_ref()?)))
        .collect::<Option<Vec<_>>>()?;
    let projected = match select.projection.as_slice() {
        [SelectItem::Wildcard(options)] if *options == WildcardAdditionalOptions::default() => {
            (0..definitions.len()).collect()
        }
        items => {
            items
                .iter()
                .map(|item| {
                    let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) =
                        item
                    else {
                        return None;
                    };
                    let key = match expr {
                        Expr::Identifier(column) => folded(column),
                        Expr::CompoundIdentifier(parts) => {
                            match parts.as_slice() {
                                [relation, column] if folded(relation) == folded(&alias.name) => {
                                    folded(column)
                                }
                                _ => return None,
                            }
                        }
                        _ => return None,
                    };
                    definitions.iter().position(|(defined, _)| *defined == key)
                })
                .collect::<Option<Vec<_>>>()?
        }
    };
    Some(RowsSubquery { document: sole_argument(args)?, definitions, projected })
}

/// The name PostgreSQL reads `ident` as, folded to lower case unless quoted.
fn folded(ident: &Ident) -> String {
    if ident.quote_style.is_some() { ident.value.clone() } else { ident.value.to_ascii_lowercase() }
}

/// Whether `expr` names the element of a `FROM` expansion aliased `alias`:
/// its column, or the alias, which PostgreSQL reads as the row's one value.
fn names_the_element(expr: &Expr, alias: Option<&TableAlias>) -> bool {
    let column = alias
        .and_then(|alias| alias.columns.first())
        .map_or("value", |column| column.name.value.as_str());
    let table = alias.map(|alias| alias.name.value.as_str());
    match expr {
        Expr::Identifier(ident) => {
            ident.value.eq_ignore_ascii_case(column)
                || table.is_some_and(|table| ident.value.eq_ignore_ascii_case(table))
        }
        Expr::CompoundIdentifier(parts) => {
            matches!(parts.as_slice(), [qualifier, name]
                if table.is_some_and(|table| qualifier.value.eq_ignore_ascii_case(table))
                    && name.value.eq_ignore_ascii_case(column))
        }
        _ => false,
    }
}

/// `x IN (SELECT <stored value> FROM json_each(<array>))` for a membership
/// test over a set packed as a JSON array, the same over the stored fields of
/// each row for a set of rows, or `None` when `query` expands no setting.
///
/// Both engines expand a NULL document into no row, so an unset setting is
/// an empty set and needs no guard.
pub(crate) fn json_set_membership<DB: sql_traits::traits::DatabaseLike>(
    translated_left: impl FnOnce() -> Result<Expr, Error>,
    query: &Query,
    negated: bool,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<Expr>, Error> {
    let Some(SetSubquery { document, cast }) = set_subquery(query) else {
        return json_rows_membership(translated_left, query, negated, schema, options);
    };
    let Some(JsonSet { array, element, pattern }) = json_set(document, schema, options)? else {
        return Ok(None);
    };
    let value = typed_reading(
        &format!("the elements of {pattern}"),
        element,
        cast,
        Expr::Identifier(Ident::new("value")),
        schema,
        options,
    )?;
    let each = table_function_factor("json_each", vec![array], None, false);
    let elements = single_expr_query(value, from_relation(each), None);
    Ok(Some(Expr::In {
        expr: Box::new(translated_left()?),
        target: InTarget::Subquery(Box::new(elements)),
        negated,
        global: false,
    }))
}

/// `(x, ...) IN (SELECT <stored field>, ... FROM json_each(<array>))` for a
/// membership test over a set of rows packed as a JSON array of objects, or
/// `None` when `query` expands no setting into rows.
fn json_rows_membership<DB: sql_traits::traits::DatabaseLike>(
    translated_left: impl FnOnce() -> Result<Expr, Error>,
    query: &Query,
    negated: bool,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<Expr>, Error> {
    let Some(rows) = rows_subquery(query) else { return Ok(None) };
    let Some((root, steps)) = document_spine(rows.document, schema, options)? else {
        return Ok(None);
    };
    let projected = rows.projected.iter().map(|&position| (position, None));
    let rows = json_rows(&root, &steps, &rows.definitions, projected, schema, options)?;
    Ok(Some(Expr::In {
        expr: Box::new(translated_left()?),
        target: InTarget::Subquery(Box::new(rows)),
        negated,
        global: false,
    }))
}

/// The rows `FROM jsonb_to_recordset(<document>) [AS] r (<key> <type>, ...)`
/// reads where a table goes, each column the alias defines under its name,
/// or `None` when `arguments` pass no setting's document.
///
/// # Errors
///
/// Refuses a call defining no column or a column without its type, since
/// PostgreSQL returns a record's fields only through a column definition
/// list, and the rows [`json_rows`] refuses.
pub(crate) fn json_rows_relation<DB: sql_traits::traits::DatabaseLike>(
    arguments: &[FunctionArg],
    alias: Option<&TableAlias>,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<Query>, Error> {
    let Some(argument) = sole_argument(arguments) else { return Ok(None) };
    let Some((root, steps)) = document_spine(argument, schema, options)? else { return Ok(None) };
    let columns = alias.map_or(&[][..], |alias| alias.columns.as_slice());
    let definitions = columns
        .iter()
        .map(|column| Some((folded(&column.name), column.data_type.as_ref()?)))
        .collect::<Option<Vec<_>>>()
        .filter(|definitions| !definitions.is_empty());
    let Some(definitions) = definitions else {
        return Err(Error::forward_refusal(format!(
            "jsonb_to_recordset() reads the rows of current_setting('{}') where a table goes, and \
             PostgreSQL returns them only through a column definition list giving each field its \
             type, as AS r (<field> <type>, ...).",
            root.name
        )));
    };
    let projected = columns.iter().map(|column| &column.name).enumerate();
    json_rows(
        &root,
        &steps,
        &definitions,
        projected.map(|(at, name)| (at, Some(name))),
        schema,
        options,
    )
    .map(Some)
}

/// `SELECT <stored field> [AS <name>], ... FROM json_each(<array>)`, the
/// rows a set of rows packed as a JSON array of objects holds, answering for
/// each `(position, name)` of `projected` the field `definitions` holds at
/// `position`.
///
/// PostgreSQL raises where the document is no array or an element is no
/// object, while SQLite's `json_each` walks an object's values and answers a
/// scalar as one row, so the replica raises PostgreSQL's message for both. A
/// key an object lacks or holds `null` under reads as `NULL`, which matches
/// no row on either engine.
fn json_rows<'n, DB: sql_traits::traits::DatabaseLike>(
    root: &DocumentRoot,
    steps: &[Step<'_>],
    definitions: &[(String, &DataType)],
    projected: impl IntoIterator<Item = (usize, Option<&'n Ident>)>,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Query, Error> {
    let (value, array, pattern) = json_document(root, steps, schema, options)?;
    let fields = row_fields(&pattern, value)?;
    let field_pattern = |key: &str| format!("the field {key} of the rows of {pattern}");
    for (key, written) in definitions {
        let field = fields.iter().find(|field| field.name == *key).ok_or_else(|| {
            Error::SessionJsonFieldNotDeclared {
                pattern: pattern.clone(),
                path: key.clone(),
                declared: fields
                    .iter()
                    .map(|field| field.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            }
        })?;
        if !same_postgres_type(
            written_type(&field.data_type, schema).as_ref(),
            written_type(written, schema).as_ref(),
            schema,
        ) {
            return Err(Error::SessionVariableTypeDisagrees {
                pattern: field_pattern(key),
                declared: field.data_type.to_string(),
                written: written.to_string(),
            });
        }
    }
    let values = projected
        .into_iter()
        .map(|(position, name)| {
            let (key, data_type) = &definitions[position];
            let text = json_operator(
                Expr::Identifier(Ident::new("value")),
                BinaryOperator::LongArrow,
                &sqlite_json_path(&pattern, core::slice::from_ref(key))?,
            );
            let value = stored_value(&field_pattern(key), data_type, text, schema, options)?;
            Ok(match name {
                Some(alias) => SelectItem::ExprWithAlias { expr: value, alias: alias.clone() },
                None => SelectItem::UnnamedExpr(value),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let raised = crate::impls::translator_impls::expr::raised_error;
    let document = case_when(
        Expr::BinaryOp {
            left: Box::new(simple_function_expr("json_type", vec![array.clone()], None)),
            op: BinaryOperator::NotEq,
            right: Box::new(string_literal("array")),
        },
        raised("cannot call jsonb_to_recordset on a non-array"),
        Some(array),
    );
    let objects = case_when(
        Expr::BinaryOp {
            left: Box::new(Expr::Identifier(Ident::new("type"))),
            op: BinaryOperator::Eq,
            right: Box::new(string_literal("object")),
        },
        number_literal("1"),
        Some(raised("argument of jsonb_to_recordset must be an array of objects")),
    );
    let each = table_function_factor("json_each", vec![document], None, false);
    let select = make_simple_select(values, from_relation(each), Some(objects));
    Ok(make_query(None, SetExpr::Select(Box::new(select))))
}

/// What `x = ANY(string_to_array(<setting>, written)[::T[]])` becomes, `cast`
/// being the element type of the written array cast. `empty_is_null` reads
/// an empty setting as NULL, as `string_to_array(NULLIF(<setting>, ''), ...)`
/// does, which answers NULL where an empty set answers false.
///
/// A set of text split on one character keeps the `instr()` search, and
/// anything else splits the setting into rows with [`split_membership`].
#[expect(
    clippy::too_many_arguments,
    reason = "The membership test needs its operand, the setting split and the schema typing it."
)]
pub(crate) fn delimited_set_membership<DB: sql_traits::traits::DatabaseLike>(
    translated_left: Expr,
    name: &str,
    written: &str,
    empty_is_null: bool,
    cast: Option<&DataType>,
    negated: bool,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let setting = setting(name, options)?;
    let pattern = setting.pattern();
    let element = setting.delimited_set(written)?;
    let elements = format!("the elements of {pattern}");
    let text = if empty_is_null {
        simple_function_expr("nullif", vec![setting.call(), string_literal("")], None)
    } else {
        setting.call()
    };
    if is_text_type(element, schema)
        && let Some(delimiter) = crate::impls::idioms::single_character(written)
    {
        typed_reading(&elements, element, cast, setting.call(), schema, options)?;
        return Ok(crate::impls::idioms::delimited_membership(
            translated_left,
            text,
            delimiter,
            negated,
        ));
    }
    let value = typed_reading(
        &elements,
        element,
        cast,
        Expr::Identifier(sqlparser::ast::Ident::new(SPLIT_ELEMENT)),
        schema,
        options,
    )?;
    Ok(split_membership(translated_left, text, written, value, negated))
}

/// The rows `unnest(string_to_array(<setting>, written)[::T[]])` reads where
/// a table goes, each element in the column `column`, `cast` being the
/// element type of the written array cast.
///
/// A NULL setting and an empty one split into no element, so the rows need
/// no read of an empty setting as NULL.
///
/// # Errors
///
/// Refuses a setting the deployment declares as no set joined by `written`
/// and a cast to another type than its elements'.
pub(crate) fn delimited_set_rows<DB: sql_traits::traits::DatabaseLike>(
    name: &str,
    written: &str,
    cast: Option<&DataType>,
    column: Ident,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Query, Error> {
    let setting = setting(name, options)?;
    let element = setting.delimited_set(written)?;
    let value = typed_reading(
        &format!("the elements of {}", setting.pattern()),
        element,
        cast,
        Expr::Identifier(Ident::new(SPLIT_ELEMENT)),
        schema,
        options,
    )?;
    Ok(split_rows(
        setting.call(),
        written,
        SelectItem::ExprWithAlias { expr: value, alias: column },
    ))
}

/// The column the rows of [`split_rows`] answer each element in.
const SPLIT_ELEMENT: &str = "pg2sqlite_element";

/// `x = ANY(string_to_array(text, delimiter)::T[])` as a membership test over
/// the elements [`split_rows`] answers, each read through `value`. A NULL
/// text answers NULL, hence the `IS NOT NULL` guard.
fn split_membership(left: Expr, text: Expr, delimiter: &str, value: Expr, negated: bool) -> Expr {
    let guard = is_not_null(text.clone());
    let elements = split_rows(text, delimiter, SelectItem::UnnamedExpr(value));
    let expr = case_when(
        guard,
        Expr::In {
            expr: Box::new(left),
            target: InTarget::Subquery(Box::new(elements)),
            negated: false,
            global: false,
        },
        None,
    );
    if negated { crate::impls::expr_helpers::not_predicate(expr) } else { expr }
}

/// The elements `string_to_array(text, delimiter)` splits `text` into, one
/// row each answering `element`, which reads the element as
/// [`SPLIT_ELEMENT`].
///
/// The recursive query splits left to right as `string_to_array` does, so a
/// longer delimiter splits where the server does. A NULL or empty text splits
/// into no row, and no element is NULL, which is what tells the anchor row
/// apart.
fn split_rows(text: Expr, delimiter: &str, element: SelectItem) -> Query {
    const TEMPLATE: &str = "WITH RECURSIVE pg2sqlite_split(pg2sqlite_element, pg2sqlite_rest) AS (\
        SELECT NULL, pg2sqlite_text WHERE pg2sqlite_text <> '' \
        UNION ALL SELECT \
        CASE WHEN instr(pg2sqlite_rest, pg2sqlite_delimiter) > 0 \
        THEN substr(pg2sqlite_rest, 1, instr(pg2sqlite_rest, pg2sqlite_delimiter) - 1) \
        ELSE pg2sqlite_rest END, \
        CASE WHEN instr(pg2sqlite_rest, pg2sqlite_delimiter) > 0 \
        THEN substr(pg2sqlite_rest, instr(pg2sqlite_rest, pg2sqlite_delimiter) + pg2sqlite_length) \
        END \
        FROM pg2sqlite_split WHERE pg2sqlite_rest IS NOT NULL) \
        SELECT pg2sqlite_element FROM pg2sqlite_split WHERE pg2sqlite_element IS NOT NULL";
    let mut query = sqlparser::parser::Parser::new(&sqlparser::dialect::SQLiteDialect {})
        .try_with_sql(TEMPLATE)
        .and_then(|mut parser| parser.parse_query())
        .expect("the split template is a constant SQLite query");
    let mut placeholders = Placeholders {
        text,
        delimiter: string_literal(delimiter),
        length: crate::impls::function_helpers::number_literal(
            &delimiter.chars().count().to_string(),
        ),
    };
    let _: core::ops::ControlFlow<()> = walk_mut(&mut *query, &mut placeholders);
    let SetExpr::Select(select) = query.body.as_mut() else {
        unreachable!("the split template answers one SELECT")
    };
    select.projection = vec![element];
    *query
}

/// The expressions [`split_rows`]'s template names by placeholder.
struct Placeholders {
    text: Expr,
    delimiter: Expr,
    length: Expr,
}

impl sqlparser::ast::VisitorMut for Placeholders {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> core::ops::ControlFlow<Self::Break> {
        if let Expr::Identifier(ident) = expr {
            let replacement = match ident.value.as_str() {
                "pg2sqlite_text" => Some(&self.text),
                "pg2sqlite_delimiter" => Some(&self.delimiter),
                "pg2sqlite_length" => Some(&self.length),
                _ => None,
            };
            if let Some(replacement) = replacement {
                *expr = replacement.clone();
            }
        }
        core::ops::ControlFlow::Continue(())
    }
}

// ── reverse ─────────────────────────────────────────────────────────────────

/// The mapping whose paired function is `name`, when one is installed.
#[must_use]
pub(crate) fn mapping_for_function<'a>(
    name: &str,
    options: &'a Pg2SqliteOptions,
) -> Option<&'a SessionVariableMapping> {
    options
        .get_session_variables()
        .iter()
        .rev()
        .find(|mapping| mapping.sqlite_function.eq_ignore_ascii_case(name))
}

/// The setting a paired function answers, read as PostgreSQL reads it:
/// `current_setting(name, true)` for a setting a request may leave unset,
/// which answers NULL there, and `current_setting(name)` otherwise.
#[must_use]
pub(crate) fn reverse_pattern(setting: Setting<'_>) -> Expr {
    let name = string_literal(setting.declared.name());
    let args = match setting.declared.presence() {
        SettingPresence::MayBeUnset => {
            vec![
                name,
                Expr::Value(ValueWithSpan {
                    value: Value::Boolean(true),
                    span: sqlparser::tokenizer::Span::empty(),
                }),
            ]
        }
        SettingPresence::Always => vec![name],
    };
    simple_function_expr("current_setting", args, None)
}

/// The PostgreSQL expression a paired function stands for when read as one
/// value: the setting, cast to its declared type unless that is text, as a
/// set joined by a delimiter reads, or to `jsonb` for a document.
pub(crate) fn reverse_expression<DB: sql_traits::traits::DatabaseLike>(
    mapping: &SessionVariableMapping,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let setting = setting(&mapping.setting, options)?;
    let cast = |data_type: DataType| {
        Expr::Cast {
            expr: Box::new(reverse_pattern(setting)),
            data_type,
            format: None,
            kind: CastKind::DoubleColon,
        }
    };
    Ok(match setting.one_value(None, schema)? {
        OneValue::Typed(declared)
            if TypeKind::of(written_type(declared, schema).as_ref(), schema) == TypeKind::Text =>
        {
            reverse_pattern(setting)
        }
        OneValue::Typed(declared) => cast(declared.clone()),
        OneValue::Document(_) => cast(DataType::JSONB),
    })
}

/// A set of rows a replica `json_each` walks, read from the paired function's
/// setting.
pub(crate) struct ReversedRowSet<'o> {
    /// The setting as messages name it.
    pub(crate) pattern: String,
    /// The fields each row holds.
    pub(crate) fields: &'o [RowField],
    /// The PostgreSQL `jsonb` document holding the rows.
    pub(crate) document: Expr,
}

/// The set of rows `mapping` pairs, its document read as none when empty
/// where `empty_is_null`.
///
/// # Errors
///
/// Refuses a setting the deployment declares as anything but a set of rows.
pub(crate) fn reverse_row_set<'o>(
    mapping: &SessionVariableMapping,
    empty_is_null: bool,
    options: &'o Pg2SqliteOptions,
) -> Result<ReversedRowSet<'o>, Error> {
    let setting = setting(&mapping.setting, options)?;
    let pattern = setting.pattern();
    let fields = match setting.declared.content() {
        SettingContent::Value(value) => row_fields(&pattern, value)?,
        SettingContent::Json(fields) => return Err(whole_document(setting, fields)),
    };
    let text = if empty_is_null {
        simple_function_expr("nullif", vec![reverse_pattern(setting), string_literal("")], None)
    } else {
        reverse_pattern(setting)
    };
    let document = Expr::Cast {
        expr: Box::new(text),
        data_type: DataType::JSONB,
        format: None,
        kind: CastKind::DoubleColon,
    };
    Ok(ReversedRowSet { pattern, fields, document })
}

/// The setting a reversed `instr()` search splits on `written`, which the
/// forward direction emits only for a set of text joined by it.
pub(crate) fn reverse_delimited_set<DB: sql_traits::traits::DatabaseLike>(
    mapping: &SessionVariableMapping,
    written: char,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let setting = setting(&mapping.setting, options)?;
    let element = setting.delimited_set(&written.to_string())?;
    if is_text_type(element, schema) {
        Ok(reverse_pattern(setting))
    } else {
        Err(Error::SessionVariableCastMissing {
            pattern: setting.pattern(),
            declared: element.to_string(),
        })
    }
}

/// The refusal a paired function called with arguments carries.
///
/// The pairing states that one SQLite function answers one setting, and that
/// function takes nothing. A call with arguments is a different function
/// wearing the same name, and passing it through would emit a name PostgreSQL
/// does not have.
#[must_use]
pub(crate) fn paired_arity_refusal(mapping: &SessionVariableMapping) -> String {
    format!(
        "{}() pairs with current_setting('{}'), which takes no argument, so a call to it with \
         arguments has no PostgreSQL equivalent.",
        mapping.sqlite_function, mapping.setting
    )
}

/// True when a call passes nothing, which is the only shape a paired function
/// has.
#[must_use]
pub(crate) fn call_has_no_arguments(args: &FunctionArguments) -> bool {
    match args {
        FunctionArguments::None => true,
        FunctionArguments::List(list) => list.args.is_empty(),
        FunctionArguments::Subquery(_) => false,
    }
}

/// Whether two spellings name one PostgreSQL type.
///
/// PostgreSQL's own aliases reach the parser as distinct variants, so `int` and
/// `integer` compare unequal as nodes while naming the same type. Folding them
/// is what lets a statement keep its own spelling while the deployment
/// declares another.
#[must_use]
pub(crate) fn same_postgres_type<DB: sql_traits::traits::DatabaseLike>(
    left: &DB::DataType,
    right: &DB::DataType,
    schema: &DB,
) -> bool {
    match (TypeKind::of(left, schema), TypeKind::of(right, schema)) {
        (TypeKind::Array(Some(left)), TypeKind::Array(Some(right))) => {
            same_postgres_type(left, right, schema)
        }
        (TypeKind::Named(left), TypeKind::Named(right)) => left.eq_ignore_ascii_case(&right),
        (left, right) => left == right,
    }
}

/// `expr` without the parentheses and plain casts to `text` over it, which
/// change nothing a membership test reads, since `current_setting` already
/// answers text.
#[must_use]
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn setting_operand(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner)
        | Expr::Cast {
            expr: inner,
            data_type: DataType::Text,
            format: None,
            kind: CastKind::Cast | CastKind::DoubleColon,
        } => setting_operand(inner),
        _ => expr,
    }
}

#[cfg(test)]
mod tests {
    use sql_traits::{structs::ParserDB, traits::RoleLike};

    use super::*;

    #[test]
    fn a_role_is_answered_only_where_one_is_settled() {
        let schema = ParserDB::parse(
            &sqlparser::dialect::PostgreSqlDialect {},
            "CREATE ROLE gateway; CREATE ROLE alice; CREATE ROLE bob;",
        )
        .expect("schema");
        let deployment =
            Deployment::new("gateway", ["alice", "bob"], []).expect("a valid deployment");
        let options = Pg2SqliteOptions::default()
            .with_deployment(deployment)
            .with_runtime_role_function("request_role");

        let error = acting_role(&schema, &options).expect_err("no role is settled").to_string();
        assert!(error.contains("request_role()"), "{error}");

        let settled = options.settled_as("bob");
        let role = acting_role(&schema, &settled).expect("a declared role").expect("bob");
        assert_eq!(role.name(), "bob");
    }
}
