//! The functions a client calls on the replica by their PostgreSQL names.
//!
//! With an acting role, the replica registers every function
//! [`ResolvedDeployment::callable_functions`] lists for a role it serves as a
//! table-valued function under its bare name, except one whose bare name
//! `with_user_defined_functions` names, which the destination registers. Its
//! body is the translation of a call to the function made as that role,
//! `SELECT * FROM f($1, ..)` for a function returning a set and
//! `SELECT f($1, ..) AS f` for one returning a value, which answers one row of
//! one column named after the function.
//!
//! [`ResolvedDeployment::callable_functions`]: sql_traits::structs::ResolvedDeployment::callable_functions

use sql_traits::{
    structs::{IdentifierCase, TargetName},
    traits::{FunctionLike, RoleLike},
};
use sqlparser::{
    ast::{ArgMode, ObjectName, Query, Statement},
    dialect::PostgreSqlDialect,
    parser::Parser,
};
use sqlstate::pg;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::{Error, SqlParseError},
    impls::{
        column_access,
        object_name::{diagnostic_function_name, written_ident},
        role_arms::{self, Arm, Arms},
        role_set::RoleSet,
        session_variable,
    },
    options::{Declaration, TranslationContext},
    script::HelperFunction,
    traits::TranslatorWithContext,
    warnings::WarningSink,
};

/// The functions a served role may call, each as the function the replica
/// registers under its bare name, none when the translation names no acting
/// role. A function whose bare name the destination registers is left to it.
/// Where the roles read different bodies under one name, the body reads for
/// each role its own and fails the statement for a role that may not call it.
///
/// # Errors
///
/// Returns [`Error::ClientFunctions`] when a role may call several
/// functions by one bare name or a bare call reaches another function, and
/// [`Error::ClientFunctionUntranslatable`] naming the first function a call
/// to which does not translate, and refuses a name under which two roles call
/// functions of different parameters or columns.
pub(crate) fn client_functions<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    context: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Vec<HelperFunction>, Error> {
    let roles = session_variable::served_roles(schema, context)?;
    let Some(deployment) = context.get_deployment().filter(|_| !roles.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut callable: Vec<(&DB::Function, RoleSet)> = Vec::new();
    for (position, role) in roles.iter().enumerate() {
        let role = role.name();
        let listing =
            |source| Error::ClientFunctions { role: role.to_owned(), source: Box::new(source) };
        let resolved = deployment.resolve(schema).map_err(|error| listing(error.into()))?;
        for function in resolved.callable_functions(role).map_err(listing)? {
            if context.declares_user_defined_function(function.target_name().name()) {
                continue;
            }
            let at = callable
                .iter()
                .position(|(listed, _)| core::ptr::eq(*listed, function))
                .unwrap_or_else(|| {
                    callable.push((function, RoleSet::empty(roles.len())));
                    callable.len() - 1
                });
            callable[at].1.insert(position);
        }
    }
    let mut hosted: Vec<Hosted<'_, DB>> = Vec::with_capacity(callable.len());
    for (function, callers) in callable {
        let called = diagnostic_function_name(schema, function)?;
        let untranslatable = |role: &str, source| {
            Error::ClientFunctionUntranslatable {
                role: role.to_owned(),
                function: signature(function, &called, schema),
                source: Box::new(source),
            }
        };
        let first = callers.held().next().map_or("", |position| roles[position].name());
        let mut arms = role_arms::per_role(Some(&callers), context, emit, |context, emit| {
            client_function(function, &called, schema, context, emit).map_err(|source| {
                match source.denial() {
                    Some(_) => source,
                    None => untranslatable(context.role_in_force().unwrap_or(first), source),
                }
            })
        })
        .map_err(|error| {
            if error.denial().is_some() { untranslatable(first, error) } else { error }
        })?;
        let head = arms.iter().find_map(|(_, arm)| {
            match arm {
                Arm::Answer(function) => Some(function.clone()),
                Arm::Denied(..) => None,
            }
        });
        let head = head.expect("a role reads an answer");
        let same = hosted.iter_mut().find(|other| other.head.name.eq_ignore_ascii_case(&head.name));
        match same {
            None => hosted.push(Hosted { function, head, callers, arms }),
            Some(other)
                if other.head.parameters == head.parameters
                    && other.head.columns == head.columns =>
            {
                other.callers = other.callers.union(&callers);
                other.arms.append(&mut arms);
            }
            Some(other) => {
                let names = |callers: &RoleSet| {
                    callers.held().map(|role| roles[role].name()).collect::<Vec<_>>().join("', '")
                };
                let listed = diagnostic_function_name(schema, other.function)?;
                return Err(Error::forward_refusal(format!(
                    "The replica registers {} and {} under the one bare name '{}', the first for \
                     the acting roles '{}' and the second for '{}', and their parameters or \
                     columns differ. Give them the same, or names of their own.",
                    signature(other.function, &listed, schema),
                    signature(function, &called, schema),
                    head.name,
                    names(&other.callers),
                    names(&callers),
                )));
            }
        }
    }
    hosted.into_iter().map(|hosted| hosted.registered(&roles, schema, context)).collect()
}

/// The function the replica registers under one bare name.
struct Hosted<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The first function a role calls by the name.
    function: &'s DB::Function,
    /// That function as one role calls it.
    head: HelperFunction,
    /// The roles that may call a function by the name.
    callers: RoleSet,
    arms: Arms<HelperFunction>,
}

impl<DB: sql_traits::traits::DatabaseLike> Hosted<'_, DB> {
    /// The function reading each role's own body.
    ///
    /// # Errors
    ///
    /// Propagates a failure to read the function's privileges.
    fn registered(
        self,
        roles: &[&DB::Role],
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<HelperFunction, Error> {
        let Self { function, head, callers, arms } = self;
        let mut bodies: Arms<Query> = arms
            .into_iter()
            .map(|(roles, arm)| {
                let arm = match arm {
                    Arm::Answer(HelperFunction { body: Statement::Query(query), .. }) => {
                        Arm::Answer(*query)
                    }
                    Arm::Answer(_) => unreachable!("a client function's body is a query"),
                    Arm::Denied(sqlstate, message) => Arm::Denied(sqlstate, message),
                };
                (roles, arm)
            })
            .collect();
        for position in callers.complement().held() {
            let (sqlstate, message) = if function.can_execute(roles[position], schema)? {
                // PostgreSQL looks the name up past a schema the role may not
                // use.
                (pg::UNDEFINED_FUNCTION, format!("function {} does not exist", head.name))
            } else {
                (
                    pg::INSUFFICIENT_PRIVILEGE,
                    format!("permission denied for function {}", head.name),
                )
            };
            let mut denied = callers.none_of();
            denied.insert(position);
            bodies.push((denied, Arm::Denied(sqlstate, message)));
        }
        let body = Statement::Query(Box::new(role_arms::united(bodies, context)));
        Ok(HelperFunction { body, ..head })
    }
}

/// `function` as the replica registers it, its body a call to it translated
/// as the acting role. A parameter PostgreSQL leaves unnamed is named after
/// its position, `pg2sqlite_argument_1` for the first.
fn client_function<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    called: &ObjectName,
    schema: &DB,
    context: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<HelperFunction, Error> {
    let target = function.target_name();
    let name = stored(&target);
    let parameters: Vec<String> = function
        .argument_names(schema)
        .zip(function.argument_modes())
        .filter(|(_, mode)| *mode != ArgMode::Out)
        .enumerate()
        .map(|(position, (parameter, _))| {
            parameter.map_or_else(
                || format!("pg2sqlite_argument_{}", position + 1),
                |parameter| stored(&parameter),
            )
        })
        .collect();
    let arguments: Vec<String> =
        (1..=parameters.len()).map(|position| format!("${position}")).collect();
    let arguments = arguments.join(", ");
    let (sql, columns) = if function.returns_set() {
        let mut columns: Vec<String> =
            function.returned_columns(schema).map(|(column, _)| stored(&column)).collect();
        if columns.is_empty() {
            columns.push(name.clone());
        }
        (format!("SELECT * FROM {called}({arguments})"), columns)
    } else {
        let column = written_ident(target.name(), target.name_is_quoted());
        (format!("SELECT {called}({arguments}) AS {column}"), vec![name.clone()])
    };
    let mut parsed = Parser::parse_sql(&PostgreSqlDialect {}, &sql)
        .map_err(|source| Error::from(SqlParseError::new(sql.clone(), source)))?;
    let (Some(statement), None) = (parsed.pop(), parsed.pop()) else {
        return Err(Error::forward_refusal(format!("{sql} parses to other than one statement.")));
    };
    let parameter_types: Vec<_> = function
        .argument_types(schema)
        .zip(function.argument_modes())
        .filter(|(_, mode)| *mode != ArgMode::Out)
        .map(|(data_type, _)| {
            sql_traits::traits::DataTypeLike::spelled(data_type, schema).into_owned()
        })
        .collect();
    let typed = context.with_parameter_types(&parameter_types);
    let written = typed.with_written_schema(schema);
    let written =
        written.with_declaration(Declaration::Statement { statement: &statement, schema });
    let translated = column_access::resolve_columns(&statement, schema, &written)?
        .translated(statement.translate_with_warnings(schema, &written, emit), &written)?;
    let [body @ Statement::Query(_)] = <[Statement; 1]>::try_from(translated).map_err(|_| {
        Error::forward_refusal(format!("{sql} translates to more than one statement."))
    })?
    else {
        return Err(Error::forward_refusal(format!("{sql} translates to no query.")));
    };
    Ok(HelperFunction { name, parameters, columns, body })
}

/// The name PostgreSQL stores `target` under, folded unless quoted.
fn stored(target: &TargetName<'_>) -> String {
    IdentifierCase::AsWritten.compared_form(target.name(), target.name_is_quoted()).into_owned()
}

/// `function` as PostgreSQL names it in a message, `api.search(text)`.
fn signature<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    called: &ObjectName,
    schema: &DB,
) -> String {
    let types: Vec<_> = function
        .argument_type_names(schema)
        .zip(function.argument_modes())
        .filter(|(_, mode)| *mode != ArgMode::Out)
        .map(|(data_type, _)| data_type.to_ascii_lowercase())
        .collect();
    format!("{called}({})", types.join(", "))
}
