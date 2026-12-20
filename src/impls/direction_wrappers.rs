//! Macro helpers for defining direction-specific helper wrappers.

macro_rules! define_direction_wrappers {
    (
        direction = $direction:ty;
        $(
            fn $fn_name:ident($arg_name:ident : $arg_ty:ty) -> $ret_ty:ty = $shared_fn:ident;
        )+
    ) => {
        $(
            pub(super) fn $fn_name<DB: sql_traits::traits::DatabaseLike>(
                $arg_name: $arg_ty,
                schema: &DB,
                options: &<$direction as crate::impls::shared_helpers::TranslationDirection<DB>>::Options<'_>,
                emit: crate::warnings::WarningSink<'_>,
            ) -> Result<$ret_ty, crate::errors::Error> {
                crate::impls::shared_helpers::$shared_fn::<$direction, DB>(
                    $arg_name, schema, options, emit,
                )
            }
        )+
    };
}

pub(crate) use define_direction_wrappers;
