//! The PostgreSQL type a declared or written type names, read through
//! [`DataTypeLike`] alone, so every type helper answers the same for a type a
//! statement writes and for one the catalog stores.

use alloc::borrow::Cow;

use sql_traits::{
    structs::ParserDB,
    traits::{CharacterLengthUnit, DataTypeLike, EnumerationKind, VectorType},
    utils::normalize_postgres_type,
};
use sqlparser::ast::DataType;

/// The width of one of PostgreSQL's integer types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntegerWidth {
    /// `smallint`, two bytes.
    Small,
    /// `integer`, four bytes.
    Regular,
    /// `bigint`, eight bytes.
    Big,
}

impl IntegerWidth {
    /// The largest value the type holds.
    pub(crate) fn max(self) -> i64 {
        match self {
            Self::Small => i64::from(i16::MAX),
            Self::Regular => i64::from(i32::MAX),
            Self::Big => i64::MAX,
        }
    }
}

/// The width of one of PostgreSQL's floating-point types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloatWidth {
    /// `real`, four bytes.
    Single,
    /// `double precision`, eight bytes.
    Double,
}

/// The type a [`DataType`] names, with the modifiers the helpers read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TypeKind<'t> {
    /// `smallint`, `integer` or `bigint`.
    Integer(IntegerWidth),
    /// An integer spelling PostgreSQL has no type for, such as `TINYINT`.
    ForeignInteger,
    /// `smallserial`, `serial` or `bigserial`, an integer with a sequence
    /// default.
    Serial(IntegerWidth),
    /// `real`, `double precision` and `float(p)`.
    Float(FloatWidth),
    /// `numeric`, with the precision and scale it declares.
    Numeric {
        /// The declared precision, `None` for a bare `numeric`.
        precision: Option<u64>,
        /// The declared scale, `None` for a bare `numeric`.
        scale: Option<i64>,
    },
    /// `boolean`.
    Boolean,
    /// `text`.
    Text,
    /// `character varying`, with its length in `unit`.
    VarChar {
        /// The declared length, `None` when unbounded.
        length: Option<u64>,
        /// What the length counts.
        unit: Option<CharacterLengthUnit>,
    },
    /// `character`, blank padded to its length in `unit`.
    Char {
        /// The declared length.
        length: Option<u64>,
        /// What the length counts.
        unit: Option<CharacterLengthUnit>,
    },
    /// A text spelling PostgreSQL has no type for, such as `CLOB`.
    ForeignText,
    /// `bytea`.
    Bytea,
    /// A binary spelling PostgreSQL has no type for, such as `BLOB`.
    ForeignBinary,
    /// `bit`, exactly `length` bits.
    Bit {
        /// The declared width.
        length: Option<u64>,
    },
    /// `bit varying`, at most `length` bits.
    VarBit {
        /// The declared maximum width, `None` when unbounded.
        length: Option<u64>,
    },
    /// `uuid`.
    Uuid,
    /// `json`.
    Json,
    /// `jsonb`.
    Jsonb,
    /// `date`.
    Date,
    /// MySQL's `DATETIME`.
    Datetime,
    /// `time`, with or without a zone.
    Time {
        /// Whether the type is `time with time zone`.
        zoned: bool,
        /// The fractional digits of a second the type keeps, `None` for all
        /// six.
        precision: Option<u64>,
    },
    /// `timestamp`, with or without a zone.
    Timestamp {
        /// Whether the type is `timestamp with time zone`.
        zoned: bool,
        /// The fractional digits of a second the type keeps, `None` for all
        /// six.
        precision: Option<u64>,
    },
    /// `interval`, whose written fields and precision
    /// [`crate::impls::interval::interval_data_type_typmod`] reads.
    Interval,
    /// `tsvector`.
    TsVector,
    /// `tsquery`.
    TsQuery,
    /// An array of the element type, `None` for an array declared without
    /// one.
    Array(Option<&'t DataType>),
    /// One of pgvector's types, where the schema installs the extension.
    Vector(VectorType),
    /// An enum type.
    Enum,
    /// Any other type, by the name it is declared under.
    Named(Cow<'t, str>),
}

impl<'t> TypeKind<'t> {
    /// The kind of `data_type` in `schema`.
    ///
    /// A built-in type whose modifiers the catalog cannot read, such as
    /// `pg_catalog.varchar(3)`, is [`TypeKind::Named`], so no helper drops a
    /// bound it was never told.
    pub(crate) fn of(data_type: &'t DataType, schema: &'t ParserDB) -> Self {
        if let Some(element) = data_type.array_element(schema) {
            return Self::Array(Some(element));
        }
        let name = data_type.name(schema);
        if name == "ARRAY" {
            return Self::Array(None);
        }
        if let Some(width) = serial_width(&name) {
            return Self::Serial(width);
        }
        if let Some(vector) = data_type.vector(schema) {
            return Self::Vector(vector);
        }
        if data_type
            .enumeration(schema)
            .is_some_and(|enumeration| enumeration.kind() == EnumerationKind::Enum)
        {
            return Self::Enum;
        }
        if data_type.typmod(schema).is_none() {
            return Self::Named(name);
        }
        let builtin = builtin(&normalize_postgres_type(&name), data_type, schema);
        builtin.unwrap_or(Self::Named(name))
    }
}

/// The kind of the built-in type `normalized` names, or `None` for a type
/// that is no built-in one.
fn builtin(normalized: &str, data_type: &DataType, schema: &ParserDB) -> Option<TypeKind<'static>> {
    let seconds = || data_type.fractional_seconds_precision(schema).filter(|digits| *digits < 6);
    Some(match normalized {
        "SMALLINT" => TypeKind::Integer(IntegerWidth::Small),
        "INT" => TypeKind::Integer(IntegerWidth::Regular),
        "BIGINT" => TypeKind::Integer(IntegerWidth::Big),
        "TINYINT" | "INT64" => TypeKind::ForeignInteger,
        "REAL" => TypeKind::Float(FloatWidth::Single),
        "DOUBLE PRECISION" | "DOUBLE" => TypeKind::Float(FloatWidth::Double),
        "NUMERIC" => {
            TypeKind::Numeric {
                precision: data_type.numeric_precision(schema),
                scale: data_type.numeric_scale(schema),
            }
        }
        "BOOLEAN" => TypeKind::Boolean,
        "TEXT" => TypeKind::Text,
        "VARCHAR" => {
            TypeKind::VarChar {
                length: data_type.max_character_length(schema),
                unit: data_type.character_length_unit(schema),
            }
        }
        "CHAR" => {
            TypeKind::Char {
                length: data_type.max_character_length(schema),
                unit: data_type.character_length_unit(schema),
            }
        }
        "CLOB" | "NVARCHAR" => TypeKind::ForeignText,
        "BYTEA" => TypeKind::Bytea,
        "BLOB" | "BINARY" | "VARBINARY" => TypeKind::ForeignBinary,
        "BIT" => TypeKind::Bit { length: data_type.max_bit_length(schema) },
        "VARBIT" => TypeKind::VarBit { length: data_type.max_bit_length(schema) },
        "UUID" => TypeKind::Uuid,
        "JSON" => TypeKind::Json,
        "JSONB" => TypeKind::Jsonb,
        "DATE" => TypeKind::Date,
        "DATETIME" => TypeKind::Datetime,
        "TIME WITHOUT TIME ZONE" => TypeKind::Time { zoned: false, precision: seconds() },
        "TIME WITH TIME ZONE" => TypeKind::Time { zoned: true, precision: seconds() },
        "TIMESTAMP WITHOUT TIME ZONE" => TypeKind::Timestamp { zoned: false, precision: seconds() },
        "TIMESTAMP WITH TIME ZONE" => TypeKind::Timestamp { zoned: true, precision: seconds() },
        "INTERVAL" => TypeKind::Interval,
        "TSVECTOR" => TypeKind::TsVector,
        "TSQUERY" => TypeKind::TsQuery,
        _ => return None,
    })
}

/// The width of the integer a serial spelling `name` stands for.
fn serial_width(name: &str) -> Option<IntegerWidth> {
    let name = name.rsplit('.').next().unwrap_or(name);
    if name.eq_ignore_ascii_case("smallserial") {
        Some(IntegerWidth::Small)
    } else if name.eq_ignore_ascii_case("serial") {
        Some(IntegerWidth::Regular)
    } else if name.eq_ignore_ascii_case("bigserial") || name.eq_ignore_ascii_case("largeserial") {
        Some(IntegerWidth::Big)
    } else {
        None
    }
}
