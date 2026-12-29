//! ACP elicitation form schema parsing and server-side validation.
//!
//! OpenCode sends a flat JSON object schema (string / enum / oneOf / boolean /
//! integer / number, plus optional `<key>_custom` companion inputs). This
//! module turns it into a small renderable form model and validates submitted
//! card values before larkline replies with `action: "accept"`.
//!
//! Unsupported structures (nested objects, arrays, unknown types, empty
//! properties, ...) are reported as [`UnsupportedSchema`] so the bridge can
//! answer `action: "cancel"` and let OpenCode continue without an answer.

use std::collections::HashSet;

use larkline_i18n::Localizer;
use serde_json::{Map, Value};

/// One selectable option in a string enum / oneOf field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// Optional `<key>_custom` companion input attached to a select field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomInput {
    pub key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub default: Option<String>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
}

/// Supported flat field kinds.
#[derive(Debug, Clone, PartialEq)]
pub enum FormFieldKind {
    StringEnum {
        options: Vec<FormOption>,
    },
    OneOf {
        options: Vec<FormOption>,
    },
    String {
        min_length: Option<usize>,
        max_length: Option<usize>,
    },
    Boolean,
    Integer {
        minimum: Option<f64>,
        maximum: Option<f64>,
        exclusive_minimum: Option<f64>,
        exclusive_maximum: Option<f64>,
    },
    Number {
        minimum: Option<f64>,
        maximum: Option<f64>,
        exclusive_minimum: Option<f64>,
        exclusive_maximum: Option<f64>,
    },
}

impl FormFieldKind {
    pub fn select_options(&self) -> Option<&[FormOption]> {
        match self {
            Self::StringEnum { options } | Self::OneOf { options } => Some(options),
            _ => None,
        }
    }
}

/// One parsed form field.
#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    pub key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub default: Option<Value>,
    pub kind: FormFieldKind,
    pub custom: Option<CustomInput>,
}

/// Parsed flat elicitation form.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ElicitationForm {
    pub fields: Vec<FormField>,
}

impl ElicitationForm {
    pub fn fields(&self) -> &[FormField] {
        &self.fields
    }

    pub fn field(&self, key: &str) -> Option<&FormField> {
        self.fields.iter().find(|field| field.key == key)
    }

    pub fn from_schema(schema: &Value) -> Result<Self, UnsupportedSchema> {
        parse_elicitation_schema(schema)
    }
}

/// Why a requested schema cannot be rendered as a form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsupportedSchema {
    NotObject,
    MissingProperties,
    EmptyProperties,
    InvalidRequired,
    InvalidProperty { field: String },
    NestedObject { field: String },
    ArrayUnsupported { field: String },
    MissingType { field: String },
    UnknownType { field: String, type_name: String },
    InvalidEnum { field: String },
    InvalidOneOf { field: String },
    InvalidCustom { field: String },
    UnsupportedKeyword { field: String, keyword: String },
}

pub type Unsupported = UnsupportedSchema;

impl std::fmt::Display for UnsupportedSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotObject => f.write_str("elicitation schema is not an object"),
            Self::MissingProperties => f.write_str("elicitation schema has no properties"),
            Self::EmptyProperties => f.write_str("elicitation schema has empty properties"),
            Self::InvalidRequired => f.write_str("elicitation schema required list is invalid"),
            Self::InvalidProperty { field } => write!(f, "invalid property `{field}`"),
            Self::NestedObject { field } => {
                write!(f, "nested object property `{field}` is unsupported")
            }
            Self::ArrayUnsupported { field } => {
                write!(f, "array property `{field}` is unsupported")
            }
            Self::MissingType { field } => write!(f, "property `{field}` has no type"),
            Self::UnknownType { field, type_name } => {
                write!(f, "property `{field}` has unknown type `{type_name}`")
            }
            Self::InvalidEnum { field } => {
                write!(f, "property `{field}` has an invalid enum")
            }
            Self::InvalidOneOf { field } => {
                write!(f, "property `{field}` has an invalid oneOf")
            }
            Self::InvalidCustom { field } => {
                write!(
                    f,
                    "custom property `{field}` is not a supported string input"
                )
            }
            Self::UnsupportedKeyword { field, keyword } => {
                write!(f, "property `{field}` uses unsupported keyword `{keyword}`")
            }
        }
    }
}

impl std::error::Error for UnsupportedSchema {}

/// Error returned for one invalid field; the bridge shows these in the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldErrorKind {
    Required,
    Type,
    Enum,
    Minimum,
    Maximum,
    MinLength,
    MaxLength,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: String,
    pub kind: FieldErrorKind,
    /// Semantic locale key for the validation message.
    pub message_key: &'static str,
}

impl FieldError {
    fn new(field: &str, kind: FieldErrorKind, message_key: &'static str) -> Self {
        Self {
            field: field.to_string(),
            kind,
            message_key,
        }
    }

    /// Localized validation message for this field error.
    pub fn message(&self, locale: Localizer) -> String {
        locale.label(self.message_key)
    }
}

/// Parse a raw JSON schema object into a flat form.
pub fn parse_elicitation_schema(schema: &Value) -> Result<ElicitationForm, UnsupportedSchema> {
    let Some(obj) = schema.as_object() else {
        return Err(UnsupportedSchema::NotObject);
    };
    if let Some(schema_type) = obj.get("type") {
        match schema_type.as_str() {
            Some("object") => {}
            Some(other) => {
                return Err(UnsupportedSchema::UnknownType {
                    field: "$".to_string(),
                    type_name: other.to_string(),
                });
            }
            None => {
                return Err(UnsupportedSchema::UnknownType {
                    field: "$".to_string(),
                    type_name: schema_type.to_string(),
                });
            }
        }
    }
    let Some(properties) = obj.get("properties").and_then(Value::as_object) else {
        return Err(UnsupportedSchema::MissingProperties);
    };
    if properties.is_empty() {
        return Err(UnsupportedSchema::EmptyProperties);
    }

    let required_set: HashSet<String> = match obj.get("required") {
        None | Some(Value::Null) => HashSet::new(),
        Some(Value::Array(items)) => {
            let mut set = HashSet::new();
            for item in items {
                let Some(key) = item.as_str() else {
                    return Err(UnsupportedSchema::InvalidRequired);
                };
                set.insert(key.to_string());
            }
            set
        }
        Some(_) => return Err(UnsupportedSchema::InvalidRequired),
    };

    let mut consumed_custom_keys = HashSet::new();
    for key in properties.keys() {
        if let Some(stem) = key.strip_suffix("_custom")
            && let Some(base_schema) = properties.get(stem)
            && schema_is_select_schema(base_schema)
        {
            consumed_custom_keys.insert(key.clone());
        }
    }

    let mut fields = Vec::new();
    for (key, value) in properties {
        if consumed_custom_keys.contains(key) {
            continue;
        }
        let custom_key = format!("{key}_custom");
        let custom = match properties.get(&custom_key) {
            Some(custom_schema) if consumed_custom_keys.contains(&custom_key) => {
                Some(parse_custom_input(&custom_key, custom_schema)?)
            }
            _ => None,
        };
        let required = required_set.contains(key);
        let field = parse_field(key, value, required, custom)?;
        fields.push(field);
    }
    Ok(ElicitationForm { fields })
}

/// Convenience wrapper for an already-deserialized JSON schema value.
pub fn parse_elicitation_form(schema: &Value) -> Result<ElicitationForm, UnsupportedSchema> {
    parse_elicitation_schema(schema)
}

fn schema_is_select_schema(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("type").and_then(Value::as_str) == Some("string")
        && (obj.get("enum").is_some() || obj.get("oneOf").is_some())
}

fn parse_custom_input(key: &str, value: &Value) -> Result<CustomInput, UnsupportedSchema> {
    let Some(obj) = value.as_object() else {
        return Err(UnsupportedSchema::InvalidCustom {
            field: key.to_string(),
        });
    };
    if obj.get("type").and_then(Value::as_str) != Some("string") {
        return Err(UnsupportedSchema::InvalidCustom {
            field: key.to_string(),
        });
    }
    if obj.get("enum").is_some()
        || obj.get("oneOf").is_some()
        || obj.get("anyOf").is_some()
        || obj.get("items").is_some()
        || obj.contains_key("multiple")
        || obj.contains_key("multiSelect")
    {
        return Err(UnsupportedSchema::InvalidCustom {
            field: key.to_string(),
        });
    }
    let (min_length, max_length) = parse_string_lengths(obj);
    Ok(CustomInput {
        key: key.to_string(),
        title: string_opt(obj.get("title")),
        description: string_opt(obj.get("description")),
        default: obj
            .get("default")
            .and_then(Value::as_str)
            .map(str::to_string),
        min_length,
        max_length,
    })
}

fn parse_field(
    key: &str,
    value: &Value,
    required: bool,
    custom: Option<CustomInput>,
) -> Result<FormField, UnsupportedSchema> {
    let Some(obj) = value.as_object() else {
        return Err(UnsupportedSchema::InvalidProperty {
            field: key.to_string(),
        });
    };

    if obj.get("properties").is_some() || obj.get("type").and_then(Value::as_str) == Some("object")
    {
        return Err(UnsupportedSchema::NestedObject {
            field: key.to_string(),
        });
    }

    let type_value = obj.get("type");
    let type_name = match type_value {
        Some(Value::String(type_name)) => Some(type_name.as_str()),
        Some(_) => {
            return Err(UnsupportedSchema::UnknownType {
                field: key.to_string(),
                type_name: type_value.map(Value::to_string).unwrap_or_default(),
            });
        }
        None => None,
    };

    if type_name == Some("array") || obj.get("items").is_some() {
        return Err(UnsupportedSchema::ArrayUnsupported {
            field: key.to_string(),
        });
    }

    for keyword in ["anyOf", "multiple", "multiSelect"] {
        if obj.contains_key(keyword) {
            return Err(UnsupportedSchema::UnsupportedKeyword {
                field: key.to_string(),
                keyword: keyword.to_string(),
            });
        }
    }

    let Some(type_name) = type_name else {
        return Err(UnsupportedSchema::MissingType {
            field: key.to_string(),
        });
    };

    let title = string_opt(obj.get("title"));
    let description = string_opt(obj.get("description"));

    let (kind, default) = match type_name {
        "string" => {
            if let Some(enum_values) = obj.get("enum") {
                let options = parse_enum_options(enum_values, key)?;
                let default = parse_select_default(obj.get("default"), &options);
                (FormFieldKind::StringEnum { options }, default)
            } else if let Some(one_of) = obj.get("oneOf") {
                let options = parse_one_of_options(one_of, key)?;
                let default = parse_select_default(obj.get("default"), &options);
                (FormFieldKind::OneOf { options }, default)
            } else {
                let (min_length, max_length) = parse_string_lengths(obj);
                let default = obj
                    .get("default")
                    .filter(|value| value.is_string())
                    .cloned();
                (
                    FormFieldKind::String {
                        min_length,
                        max_length,
                    },
                    default,
                )
            }
        }
        "boolean" => (
            FormFieldKind::Boolean,
            obj.get("default")
                .filter(|value| value.is_boolean())
                .cloned(),
        ),
        "integer" => {
            let (minimum, maximum, exclusive_minimum, exclusive_maximum) = parse_number_bounds(obj);
            let default = obj
                .get("default")
                .filter(|value| {
                    value
                        .as_f64()
                        .is_some_and(|number| number.is_finite() && number.fract() == 0.0)
                })
                .cloned();
            (
                FormFieldKind::Integer {
                    minimum,
                    maximum,
                    exclusive_minimum,
                    exclusive_maximum,
                },
                default,
            )
        }
        "number" => {
            let (minimum, maximum, exclusive_minimum, exclusive_maximum) = parse_number_bounds(obj);
            let default = obj
                .get("default")
                .filter(|value| value.as_f64().is_some_and(f64::is_finite))
                .cloned();
            (
                FormFieldKind::Number {
                    minimum,
                    maximum,
                    exclusive_minimum,
                    exclusive_maximum,
                },
                default,
            )
        }
        other => {
            return Err(UnsupportedSchema::UnknownType {
                field: key.to_string(),
                type_name: other.to_string(),
            });
        }
    };

    Ok(FormField {
        key: key.to_string(),
        title,
        description,
        required,
        default,
        kind,
        custom,
    })
}

fn parse_enum_options(value: &Value, field: &str) -> Result<Vec<FormOption>, UnsupportedSchema> {
    let Some(items) = value.as_array() else {
        return Err(UnsupportedSchema::InvalidEnum {
            field: field.to_string(),
        });
    };
    if items.is_empty() {
        return Err(UnsupportedSchema::InvalidEnum {
            field: field.to_string(),
        });
    }
    let mut options = Vec::with_capacity(items.len());
    for item in items {
        let Some(value) = item.as_str() else {
            return Err(UnsupportedSchema::InvalidEnum {
                field: field.to_string(),
            });
        };
        options.push(FormOption {
            value: value.to_string(),
            label: value.to_string(),
            description: None,
        });
    }
    Ok(options)
}

fn parse_one_of_options(value: &Value, field: &str) -> Result<Vec<FormOption>, UnsupportedSchema> {
    let Some(items) = value.as_array() else {
        return Err(UnsupportedSchema::InvalidOneOf {
            field: field.to_string(),
        });
    };
    if items.is_empty() {
        return Err(UnsupportedSchema::InvalidOneOf {
            field: field.to_string(),
        });
    }
    let mut options = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(UnsupportedSchema::InvalidOneOf {
                field: field.to_string(),
            });
        };
        let value = obj
            .get("const")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                obj.get("enum")
                    .and_then(Value::as_array)
                    .filter(|values| values.len() == 1)
                    .and_then(|values| values[0].as_str())
                    .map(str::to_string)
            });
        let Some(value) = value else {
            return Err(UnsupportedSchema::InvalidOneOf {
                field: field.to_string(),
            });
        };
        let label = string_opt(obj.get("title")).unwrap_or_else(|| value.clone());
        options.push(FormOption {
            value,
            label,
            description: string_opt(obj.get("description")),
        });
    }
    Ok(options)
}

fn parse_select_default(value: Option<&Value>, options: &[FormOption]) -> Option<Value> {
    let candidate = value?.as_str()?;
    options
        .iter()
        .any(|option| option.value == candidate)
        .then(|| Value::String(candidate.to_string()))
}

fn parse_string_lengths(obj: &Map<String, Value>) -> (Option<usize>, Option<usize>) {
    let min = obj
        .get("minLength")
        .or_else(|| obj.get("min_length"))
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok());
    let max = obj
        .get("maxLength")
        .or_else(|| obj.get("max_length"))
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok());
    (min, max)
}

fn parse_number_bounds(
    obj: &Map<String, Value>,
) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let mut minimum = obj.get("minimum").and_then(Value::as_f64);
    let mut maximum = obj.get("maximum").and_then(Value::as_f64);
    let mut exclusive_minimum = obj.get("exclusiveMinimum").and_then(Value::as_f64);
    let mut exclusive_maximum = obj.get("exclusiveMaximum").and_then(Value::as_f64);

    if obj.get("exclusiveMinimum").and_then(Value::as_bool) == Some(true) {
        exclusive_minimum = minimum.take();
    }
    if obj.get("exclusiveMaximum").and_then(Value::as_bool) == Some(true) {
        exclusive_maximum = maximum.take();
    }
    (minimum, maximum, exclusive_minimum, exclusive_maximum)
}

fn string_opt(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

/// Validate submitted card values against the parsed form.
///
/// Returns only schema-allowed top-level keys. `<key>_custom` companion
/// values are merged into their base field and omitted from the output:
/// a non-empty custom answer replaces the selected option.
pub fn validate_elicitation(
    form: &ElicitationForm,
    submitted: &Value,
) -> Result<Value, Vec<FieldError>> {
    let Some(obj) = submitted.as_object() else {
        return Err(vec![FieldError::new(
            "",
            FieldErrorKind::Type,
            "kernel.elicitation.submission_not_object",
        )]);
    };

    let mut errors = Vec::new();
    let mut output = Map::new();
    for field in &form.fields {
        match validate_field(field, obj) {
            Ok(Some(value)) => {
                output.insert(field.key.clone(), value);
            }
            Ok(None) => {}
            Err(mut field_errors) => errors.append(&mut field_errors),
        }
    }
    if errors.is_empty() {
        Ok(Value::Object(output))
    } else {
        Err(errors)
    }
}

fn validate_field(
    field: &FormField,
    submitted: &Map<String, Value>,
) -> Result<Option<Value>, Vec<FieldError>> {
    let base = submitted.get(&field.key).filter(|value| !value.is_null());
    let custom_raw = field
        .custom
        .as_ref()
        .and_then(|custom| submitted.get(&custom.key))
        .filter(|value| !value.is_null());

    let mut custom_value: Option<String> = None;
    if let Some(custom_def) = &field.custom
        && let Some(raw) = custom_raw
    {
        match raw {
            Value::String(text) => {
                if !text.trim().is_empty() {
                    let mut errors = Vec::new();
                    let length = text.chars().count();
                    if let Some(min) = custom_def.min_length
                        && length < min
                    {
                        errors.push(FieldError::new(
                            &custom_def.key,
                            FieldErrorKind::MinLength,
                            "kernel.elicitation.custom_too_short",
                        ));
                    }
                    if let Some(max) = custom_def.max_length
                        && length > max
                    {
                        errors.push(FieldError::new(
                            &custom_def.key,
                            FieldErrorKind::MaxLength,
                            "kernel.elicitation.custom_too_long",
                        ));
                    }
                    if errors.is_empty() {
                        custom_value = Some(text.clone());
                    } else {
                        return Err(errors);
                    }
                }
            }
            _ => {
                return Err(vec![FieldError::new(
                    &custom_def.key,
                    FieldErrorKind::Type,
                    "kernel.elicitation.custom_must_be_string",
                )]);
            }
        }
    }

    match &field.kind {
        FormFieldKind::StringEnum { options } | FormFieldKind::OneOf { options } => {
            validate_select(field, base, custom_value, options)
        }
        FormFieldKind::String {
            min_length,
            max_length,
        } => match base {
            None => {
                if field.required {
                    Err(vec![FieldError::new(
                        &field.key,
                        FieldErrorKind::Required,
                        "kernel.elicitation.required",
                    )])
                } else {
                    Ok(None)
                }
            }
            Some(Value::String(text)) => {
                if field.required && text.is_empty() {
                    return Err(vec![FieldError::new(
                        &field.key,
                        FieldErrorKind::Required,
                        "kernel.elicitation.required",
                    )]);
                }
                let length = text.chars().count();
                let mut errors = Vec::new();
                if let Some(min) = min_length
                    && length < *min
                {
                    errors.push(FieldError::new(
                        &field.key,
                        FieldErrorKind::MinLength,
                        "kernel.elicitation.too_short",
                    ));
                }
                if let Some(max) = max_length
                    && length > *max
                {
                    errors.push(FieldError::new(
                        &field.key,
                        FieldErrorKind::MaxLength,
                        "kernel.elicitation.too_long",
                    ));
                }
                if errors.is_empty() {
                    Ok(Some(Value::String(text.clone())))
                } else {
                    Err(errors)
                }
            }
            Some(_) => Err(vec![FieldError::new(
                &field.key,
                FieldErrorKind::Type,
                "kernel.elicitation.must_be_string",
            )]),
        },
        FormFieldKind::Boolean => match base {
            None => required_or_ok(field),
            Some(Value::Bool(flag)) => Ok(Some(Value::Bool(*flag))),
            Some(_) => Err(vec![FieldError::new(
                &field.key,
                FieldErrorKind::Type,
                "kernel.elicitation.must_be_boolean",
            )]),
        },
        FormFieldKind::Integer {
            minimum,
            maximum,
            exclusive_minimum,
            exclusive_maximum,
        } => {
            let Some(value) = base else {
                return required_or_ok(field);
            };
            let Some(integer) = value.as_i64() else {
                return Err(vec![FieldError::new(
                    &field.key,
                    FieldErrorKind::Type,
                    "kernel.elicitation.must_be_integer",
                )]);
            };
            check_number_bounds(
                &field.key,
                integer as f64,
                *minimum,
                *maximum,
                *exclusive_minimum,
                *exclusive_maximum,
            )?;
            Ok(Some(Value::from(integer)))
        }
        FormFieldKind::Number {
            minimum,
            maximum,
            exclusive_minimum,
            exclusive_maximum,
        } => {
            let Some(value) = base else {
                return required_or_ok(field);
            };
            let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
                return Err(vec![FieldError::new(
                    &field.key,
                    FieldErrorKind::Type,
                    "kernel.elicitation.must_be_number",
                )]);
            };
            check_number_bounds(
                &field.key,
                number,
                *minimum,
                *maximum,
                *exclusive_minimum,
                *exclusive_maximum,
            )?;
            Ok(Some(value.clone()))
        }
    }
}

fn required_or_ok(field: &FormField) -> Result<Option<Value>, Vec<FieldError>> {
    if field.required {
        Err(vec![FieldError::new(
            &field.key,
            FieldErrorKind::Required,
            "kernel.elicitation.required",
        )])
    } else {
        Ok(None)
    }
}

fn validate_select(
    field: &FormField,
    base: Option<&Value>,
    custom: Option<String>,
    options: &[FormOption],
) -> Result<Option<Value>, Vec<FieldError>> {
    let is_option = |candidate: &str| options.iter().any(|option| option.value == candidate);

    if let Some(custom) = custom {
        match base {
            None | Some(Value::String(_)) => {
                // Custom replaces the selected option entirely.
                return Ok(Some(Value::String(custom)));
            }
            Some(_) => {
                return Err(vec![FieldError::new(
                    &field.key,
                    FieldErrorKind::Type,
                    "kernel.elicitation.must_be_string",
                )]);
            }
        }
    }

    match base {
        None => {
            if field.required {
                Err(vec![FieldError::new(
                    &field.key,
                    FieldErrorKind::Required,
                    "kernel.elicitation.required",
                )])
            } else {
                Ok(None)
            }
        }
        Some(Value::String(text)) => {
            if is_option(text) {
                Ok(Some(Value::String(text.clone())))
            } else {
                Err(vec![FieldError::new(
                    &field.key,
                    FieldErrorKind::Enum,
                    "kernel.elicitation.invalid_option",
                )])
            }
        }
        Some(_) => Err(vec![FieldError::new(
            &field.key,
            FieldErrorKind::Type,
            "kernel.elicitation.must_be_string",
        )]),
    }
}

fn check_number_bounds(
    field: &str,
    number: f64,
    minimum: Option<f64>,
    maximum: Option<f64>,
    exclusive_minimum: Option<f64>,
    exclusive_maximum: Option<f64>,
) -> Result<(), Vec<FieldError>> {
    if let Some(min) = minimum
        && number < min
    {
        return Err(vec![FieldError::new(
            field,
            FieldErrorKind::Minimum,
            "kernel.elicitation.below_minimum",
        )]);
    }
    if let Some(max) = maximum
        && number > max
    {
        return Err(vec![FieldError::new(
            field,
            FieldErrorKind::Maximum,
            "kernel.elicitation.above_maximum",
        )]);
    }
    if let Some(min) = exclusive_minimum
        && number <= min
    {
        return Err(vec![FieldError::new(
            field,
            FieldErrorKind::Minimum,
            "kernel.elicitation.must_exceed_minimum",
        )]);
    }
    if let Some(max) = exclusive_maximum
        && number >= max
    {
        return Err(vec![FieldError::new(
            field,
            FieldErrorKind::Maximum,
            "kernel.elicitation.must_be_below_maximum",
        )]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "title": "Name", "description": "Your name" },
                "choice": {
                    "type": "string",
                    "title": "Choice",
                    "enum": ["a", "b"]
                },
                "option": {
                    "type": "string",
                    "title": "Option",
                    "oneOf": [
                        { "const": "one", "title": "Option One", "description": "first" },
                        { "const": "two", "title": "Option Two" }
                    ]
                },
                "agree": { "type": "boolean", "default": false },
                "count": { "type": "integer", "minimum": 1, "maximum": 10, "default": 2 },
                "ratio": { "type": "number", "minimum": 0.5, "exclusiveMaximum": 2.0 }
            },
            "required": ["name", "choice"]
        })
    }

    #[test]
    fn parses_flat_schema_fields_and_options() {
        let form = parse_elicitation_schema(&sample_schema()).expect("parse schema");
        assert_eq!(form.fields().len(), 6);
        let name = form.field("name").unwrap();
        assert_eq!(name.title.as_deref(), Some("Name"));
        assert!(name.required);
        assert_eq!(
            name.kind,
            FormFieldKind::String {
                min_length: None,
                max_length: None
            }
        );

        let choice = form.field("choice").unwrap();
        assert_eq!(
            choice.kind,
            FormFieldKind::StringEnum {
                options: vec![
                    FormOption {
                        value: "a".into(),
                        label: "a".into(),
                        description: None
                    },
                    FormOption {
                        value: "b".into(),
                        label: "b".into(),
                        description: None
                    }
                ]
            }
        );

        match &form.field("option").unwrap().kind {
            FormFieldKind::OneOf { options } => {
                assert_eq!(options[0].value, "one");
                assert_eq!(options[0].label, "Option One");
                assert_eq!(options[0].description.as_deref(), Some("first"));
                assert_eq!(options[1].label, "Option Two");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(form.field("agree").unwrap().default, Some(json!(false)));
        assert_eq!(form.field("count").unwrap().default, Some(json!(2)));
        assert!(!form.field("ratio").unwrap().required);
    }

    #[test]
    fn parses_custom_companion_for_single_select() {
        let schema = json!({
            "type": "object",
            "properties": {
                "pick": {
                    "type": "string",
                    "oneOf": [
                        { "const": "a", "title": "A" },
                        { "const": "b", "title": "B" }
                    ]
                },
                "pick_custom": {
                    "type": "string",
                    "title": "Other",
                    "description": "Type your own answer",
                    "minLength": 2
                }
            },
            "required": ["pick"]
        });
        let form = parse_elicitation_schema(&schema).expect("parse custom schema");
        assert_eq!(form.fields().len(), 1);
        let pick = form.field("pick").unwrap();
        let custom = pick.custom.as_ref().unwrap();
        assert_eq!(custom.key, "pick_custom");
        assert_eq!(custom.title.as_deref(), Some("Other"));
        assert_eq!(custom.min_length, Some(2));
        assert!(form.field("pick_custom").is_none());
    }

    #[test]
    fn arrays_and_unsupported_keywords_degrade_as_unsupported() {
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": {
                    "tags": {
                        "type": "array",
                        "items": {
                            "anyOf": [
                                { "const": "x", "title": "X" },
                                { "const": "y", "title": "Y" }
                            ]
                        }
                    }
                }
            })),
            Err(UnsupportedSchema::ArrayUnsupported {
                field: "tags".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": {
                    "tags": { "type": "array", "items": { "enum": ["a", "b"] } }
                }
            })),
            Err(UnsupportedSchema::ArrayUnsupported {
                field: "tags".into()
            })
        );
        for keyword in ["anyOf", "multiple", "multiSelect"] {
            let mut schema = json!({
                "type": "object",
                "properties": {
                    "pick": {
                        "type": "string",
                        "enum": ["a", "b"]
                    }
                }
            });
            schema["properties"]["pick"][keyword] = json!(true);
            assert_eq!(
                parse_elicitation_schema(&schema),
                Err(UnsupportedSchema::UnsupportedKeyword {
                    field: "pick".into(),
                    keyword: keyword.into()
                })
            );
        }
        // A schema with only anyOf and no scalar type also degrades.
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": {
                    "pick": {
                        "anyOf": [
                            { "const": "a", "title": "A" },
                            { "const": "b", "title": "B" }
                        ]
                    }
                }
            })),
            Err(UnsupportedSchema::UnsupportedKeyword {
                field: "pick".into(),
                keyword: "anyOf".into()
            })
        );
    }

    #[test]
    fn rejects_unsupported_schemas_with_specific_reasons() {
        assert_eq!(
            parse_elicitation_schema(&json!("x")),
            Err(UnsupportedSchema::NotObject)
        );
        assert_eq!(
            parse_elicitation_schema(&json!({ "type": "object" })),
            Err(UnsupportedSchema::MissingProperties)
        );
        assert_eq!(
            parse_elicitation_schema(&json!({ "type": "object", "properties": {} })),
            Err(UnsupportedSchema::EmptyProperties)
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": {
                    "nested": { "type": "object", "properties": { "x": { "type": "string" } } }
                }
            })),
            Err(UnsupportedSchema::NestedObject {
                field: "nested".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": { "list": { "type": "array", "items": { "type": "string" } } }
            })),
            Err(UnsupportedSchema::ArrayUnsupported {
                field: "list".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": { "mystery": { "type": "date" } }
            })),
            Err(UnsupportedSchema::UnknownType {
                field: "mystery".into(),
                type_name: "date".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": { "untyped": { "title": "No type" } }
            })),
            Err(UnsupportedSchema::MissingType {
                field: "untyped".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": { "bad": { "type": "string", "enum": [] } }
            })),
            Err(UnsupportedSchema::InvalidEnum {
                field: "bad".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": {
                    "bad": { "type": "string", "oneOf": [{ "title": "no const" }] }
                }
            })),
            Err(UnsupportedSchema::InvalidOneOf {
                field: "bad".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": {
                    "pick": { "type": "string", "enum": ["a"] },
                    "pick_custom": { "type": "boolean" }
                }
            })),
            Err(UnsupportedSchema::InvalidCustom {
                field: "pick_custom".into()
            })
        );
        assert_eq!(
            parse_elicitation_schema(&json!({
                "type": "object",
                "properties": { "x": { "type": "string" } },
                "required": "x"
            })),
            Err(UnsupportedSchema::InvalidRequired)
        );
    }

    #[test]
    fn validates_required_types_enums_numbers_and_filters_unknown_fields() {
        let form = parse_elicitation_schema(&sample_schema()).unwrap();
        let submitted = json!({
            "name": "Ada",
            "choice": "a",
            "option": "two",
            "agree": true,
            "count": 10,
            "ratio": 1.5,
            "unknown_field": "dropped"
        });
        let accepted = validate_elicitation(&form, &submitted).expect("valid submission");
        assert_eq!(
            accepted,
            json!({
                "name": "Ada",
                "choice": "a",
                "option": "two",
                "agree": true,
                "count": 10,
                "ratio": 1.5
            })
        );

        let missing = validate_elicitation(&form, &json!({ "choice": "a" })).unwrap_err();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].field, "name");
        assert_eq!(missing[0].kind, FieldErrorKind::Required);
        assert_eq!(missing[0].message(Localizer::zh()), "此项为必填");
        assert_eq!(
            missing[0].message(Localizer::en()),
            "This field is required"
        );

        let bad_choice =
            validate_elicitation(&form, &json!({ "name": "Ada", "choice": "c" })).unwrap_err();
        assert_eq!(bad_choice[0].field, "choice");
        assert_eq!(bad_choice[0].kind, FieldErrorKind::Enum);

        let bad_types = validate_elicitation(
            &form,
            &json!({
                "name": 1,
                "choice": "a",
                "agree": "yes",
                "count": 2.5,
                "ratio": "1.5"
            }),
        )
        .unwrap_err();
        let fields: Vec<&str> = bad_types.iter().map(|error| error.field.as_str()).collect();
        assert_eq!(fields, vec!["name", "agree", "count", "ratio"]);
        assert!(
            bad_types
                .iter()
                .all(|error| error.kind == FieldErrorKind::Type)
        );

        let out_of_range = validate_elicitation(
            &form,
            &json!({
                "name": "Ada",
                "choice": "a",
                "count": 11,
                "ratio": 2.0
            }),
        )
        .unwrap_err();
        let kinds: Vec<(String, FieldErrorKind)> = out_of_range
            .iter()
            .map(|error| (error.field.clone(), error.kind))
            .collect();
        assert!(kinds.contains(&("count".into(), FieldErrorKind::Maximum)));
        assert!(kinds.contains(&("ratio".into(), FieldErrorKind::Maximum)));
    }

    #[test]
    fn validates_string_length_and_non_object_submission() {
        let form = parse_elicitation_schema(&json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "minLength": 2, "maxLength": 4 }
            }
        }))
        .unwrap();
        assert_eq!(
            validate_elicitation(&form, &json!({ "code": "ab" })).unwrap(),
            json!({ "code": "ab" })
        );
        let too_short = validate_elicitation(&form, &json!({ "code": "a" })).unwrap_err();
        assert_eq!(too_short[0].kind, FieldErrorKind::MinLength);
        let too_long = validate_elicitation(&form, &json!({ "code": "abcde" })).unwrap_err();
        assert_eq!(too_long[0].kind, FieldErrorKind::MaxLength);
        let not_object = validate_elicitation(&form, &json!("x")).unwrap_err();
        assert_eq!(not_object[0].kind, FieldErrorKind::Type);

        let required_string = parse_elicitation_schema(&json!({
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "required": ["name"]
        }))
        .unwrap();
        let empty = validate_elicitation(&required_string, &json!({ "name": "" })).unwrap_err();
        assert_eq!(empty[0].kind, FieldErrorKind::Required);
    }

    #[test]
    fn custom_single_select_replaces_selected_value_and_satisfies_required() {
        let form = parse_elicitation_schema(&json!({
            "type": "object",
            "properties": {
                "pick": {
                    "type": "string",
                    "oneOf": [{ "const": "a", "title": "A" }]
                },
                "pick_custom": { "type": "string" }
            },
            "required": ["pick"]
        }))
        .unwrap();

        let replaced =
            validate_elicitation(&form, &json!({ "pick": "a", "pick_custom": "my answer" }))
                .unwrap();
        assert_eq!(replaced, json!({ "pick": "my answer" }));

        let custom_only =
            validate_elicitation(&form, &json!({ "pick_custom": "only custom" })).unwrap();
        assert_eq!(custom_only, json!({ "pick": "only custom" }));

        let blank_custom =
            validate_elicitation(&form, &json!({ "pick": "a", "pick_custom": "   " })).unwrap();
        assert_eq!(blank_custom, json!({ "pick": "a" }));

        let required_missing =
            validate_elicitation(&form, &json!({ "pick_custom": "" })).unwrap_err();
        assert_eq!(required_missing[0].kind, FieldErrorKind::Required);

        let bad_custom =
            validate_elicitation(&form, &json!({ "pick": "a", "pick_custom": 123 })).unwrap_err();
        assert_eq!(bad_custom[0].field, "pick_custom");
        assert_eq!(bad_custom[0].kind, FieldErrorKind::Type);
    }

    #[test]
    fn array_values_are_rejected_for_select_fields() {
        let form = parse_elicitation_schema(&json!({
            "type": "object",
            "properties": {
                "pick": { "type": "string", "enum": ["a", "b"] }
            }
        }))
        .unwrap();
        let error = validate_elicitation(&form, &json!({ "pick": ["a", "b"] })).unwrap_err();
        assert_eq!(error[0].field, "pick");
        assert_eq!(error[0].kind, FieldErrorKind::Type);
    }

    #[test]
    fn optional_fields_can_be_omitted_and_custom_companion_is_not_emitted() {
        let schema = json!({
            "type": "object",
            "properties": {
                "note": { "type": "string" },
                "pick": { "type": "string", "enum": ["a", "b"] },
                "pick_custom": { "type": "string" }
            }
        });
        let form = parse_elicitation_schema(&schema).unwrap();
        let output = validate_elicitation(&form, &json!({ "pick": "b" })).unwrap();
        assert_eq!(output, json!({ "pick": "b" }));
        assert!(output.get("pick_custom").is_none());

        let custom = validate_elicitation(&form, &json!({ "pick_custom": "z" })).unwrap();
        assert_eq!(custom, json!({ "pick": "z" }));
        assert!(custom.get("pick_custom").is_none());
    }

    #[test]
    fn parse_elicitation_form_accepts_protocol_schema_type() {
        let schema = json!({
            "type": "object",
            "properties": { "ok": { "type": "boolean" } },
            "required": ["ok"]
        });
        let form = parse_elicitation_form(&schema).unwrap();
        assert_eq!(form.fields.len(), 1);
        assert_eq!(
            validate_elicitation(&form, &json!({ "ok": false })).unwrap(),
            json!({ "ok": false })
        );
    }

    #[test]
    fn integer_validation_rejects_float_and_out_of_range_numbers() {
        let form = parse_elicitation_schema(&json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "minimum": 1, "maximum": 10 }
            }
        }))
        .unwrap();
        for bad in [json!(3.0), json!(2.5), json!(9223372036854775808u64)] {
            let errors = validate_elicitation(&form, &json!({ "count": bad })).unwrap_err();
            assert_eq!(errors[0].field, "count");
            assert_eq!(errors[0].kind, FieldErrorKind::Type);
        }
        let accepted = validate_elicitation(&form, &json!({ "count": 3 })).unwrap();
        assert_eq!(accepted, json!({ "count": 3 }));
    }
}
