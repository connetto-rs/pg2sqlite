//! The `TimeZone` a request runs in, on whose calendar PostgreSQL adds the
//! months and days of an interval to a `timestamptz`.
//!
//! The deployment passed with `with_deployment` and the acting role named with
//! `with_acting_role` settle the zone, through the role settings the schema
//! declares and the deployment's server default. Under
//! `with_runtime_role_function` it is the zone every acting role shares. The
//! replica computes that calendar with SQLite's date modifiers when the zone
//! keeps one offset, and the translation refuses it when the offset changes.

use sql_traits::{
    errors::DeploymentError,
    structs::{Deployment, RequestTimeZone, ResolvedDeployment},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, options::Pg2SqliteOptions};

/// The calendar of the request's zone, as the replica computes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestZone {
    /// One offset forever, in seconds east of UTC, UTC itself at zero.
    Fixed(i32),
    /// A zone whose offset changes, named as `SHOW timezone` prints it.
    Changing(String),
}

impl RequestZone {
    /// The UTC offset in seconds the zone gives the `YYYY-MM-DD HH:MM:SS[.f]`
    /// wall clock `local`, as PostgreSQL reads a `timestamptz` written without
    /// an offset.
    ///
    /// # Errors
    ///
    /// Refuses a clock outside PostgreSQL's timestamps.
    pub(crate) fn offset_at(&self, local: &str) -> Result<i64, Error> {
        use sql_values::postgres::{InputContext, PgTimeZone, PgTimestamp, PgTimestampTz};
        let name = match self {
            Self::Fixed(offset) => return Ok(i64::from(*offset)),
            Self::Changing(name) => name,
        };
        let refusal = |reason: &dyn core::fmt::Display| {
            Error::forward_refusal(format!(
                "the wall clock `{local}` cannot be read in the zone '{name}': {reason}."
            ))
        };
        let zone = PgTimeZone::parse(name).map_err(|error| refusal(&error))?;
        let wall =
            PgTimestamp::parse(local, InputContext::new()).map_err(|error| refusal(&error))?;
        let instant = PgTimestampTz::parse(local, InputContext::new().with_time_zone(&zone))
            .map_err(|error| refusal(&error))?;
        Ok((wall.pg_micros() - instant.pg_micros()) / 1_000_000)
    }
}

/// Why no request zone resolves.
#[derive(Debug, Clone)]
pub(crate) enum ZoneUnavailable {
    /// No deployment is configured.
    NoDeployment,
    /// The deployment cannot answer for the request.
    Deployment(DeploymentError),
    /// Two acting roles a runtime role function answers run in different
    /// zones, as this says.
    RolesDiffer(String),
}

impl ZoneUnavailable {
    /// The refusal of `operation`, which needs to `need` the request's zone.
    pub(crate) fn refusal(&self, operation: &str, need: &str) -> Error {
        let cause = match self {
            Self::NoDeployment => {
                "no deployment is configured. Pass the deployment with `with_deployment(...)`, \
                 with the server's zone or a role setting giving one."
                    .to_string()
            }
            Self::Deployment(DeploymentError::NoDefaultTimeZone) => {
                format!(
                    "{}. Declare the server's zone with `Deployment::with_default_time_zone`, or \
                     set it with `ALTER ROLE ... SET timezone`.",
                    DeploymentError::NoDefaultTimeZone
                )
            }
            Self::Deployment(error) => format!("{error}."),
            Self::RolesDiffer(difference) => format!("{difference}."),
        };
        Error::forward_refusal(format!(
            "`{operation}` needs to {need} the request's TimeZone, which this translation cannot \
             resolve, because {cause}"
        ))
    }
}

impl From<RequestTimeZone<'_>> for RequestZone {
    fn from(resolved: RequestTimeZone<'_>) -> Self {
        let zone = resolved.zone();
        match zone.fixed_offset() {
            Some(offset) => Self::Fixed(offset),
            None => Self::Changing(zone.name().to_string()),
        }
    }
}

/// The request's zone, from the deployment in `options` against the roles and
/// role settings `schema` declares. It is the acting role's when `options`
/// names one, the zone every acting role shares when a function answers the
/// role, and the zone the connection has before any `SET ROLE` otherwise.
pub(crate) fn resolve<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<RequestZone, ZoneUnavailable> {
    let deployment = options.get_deployment().ok_or(ZoneUnavailable::NoDeployment)?;
    let resolved = deployment.resolve(schema).map_err(ZoneUnavailable::Deployment)?;
    let zone = match options.role_in_force() {
        Some(acting_role) => resolved.time_zone(acting_role),
        None if options.get_runtime_role_function().is_some() => {
            return shared_zone(deployment, &resolved);
        }
        None => resolved.login_time_zone(),
    };
    zone.map(RequestZone::from).map_err(ZoneUnavailable::Deployment)
}

/// The zone every acting role of `deployment` runs in.
///
/// Roles whose zones fail to resolve for one reason share it, as those
/// falling to a server default the deployment does not declare do.
fn shared_zone<DB: sql_traits::traits::DatabaseLike>(
    deployment: &Deployment,
    resolved: &ResolvedDeployment<'_, DB>,
) -> Result<RequestZone, ZoneUnavailable> {
    let mut roles = deployment.acting_roles();
    let first = roles.next().expect("a deployment declares an acting role");
    let shared = resolved.time_zone(first);
    for role in roles {
        let zone = resolved.time_zone(role);
        let agree = match (&shared, &zone) {
            (Ok(shared), Ok(zone)) => RequestZone::from(*shared) == RequestZone::from(*zone),
            (Err(shared), Err(error)) => shared == error,
            _ => false,
        };
        if !agree {
            let named = |zone: Result<RequestTimeZone<'_>, DeploymentError>| {
                match zone {
                    Ok(zone) => format!("'{}'", zone.zone().name()),
                    Err(error) => format!("one that does not resolve ({error})"),
                }
            };
            return Err(ZoneUnavailable::RolesDiffer(format!(
                "the acting roles '{first}' and '{role}' run in different time zones, {} and {}",
                named(shared),
                named(zone)
            )));
        }
    }
    shared.map(RequestZone::from).map_err(ZoneUnavailable::Deployment)
}

/// Refuses acting roles running in different time zones, for a translation
/// serving every one of them, whether or not a statement reads the zone.
pub(crate) fn check_shared<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<(), Error> {
    match resolve(schema, options) {
        Err(ZoneUnavailable::RolesDiffer(difference)) => {
            Err(Error::forward_refusal(format!(
                "One translation serving every acting role needs them to share a time zone, and \
                 {difference}. Give them one zone, or translate for each role with \
                 translate_with_manifest_as(...)."
            )))
        }
        _ => Ok(()),
    }
}
