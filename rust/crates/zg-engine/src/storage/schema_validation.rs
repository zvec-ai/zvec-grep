//! Inspect vector schemas and validate FTS parameters through the native field schema API.

use std::ffi::CStr;
use std::os::raw::{c_char, c_void};

use zvec_rust::sys::{self, zvec_error_code_t};
use zvec_rust::{Collection, DataType, Error, ErrorCode, IndexType, MetricType, Result};

/// Native vector field properties not exposed by zvec-rust's schema reader.
pub(super) struct VectorFieldInfo {
    pub data_type: DataType,
    pub index_type: IndexType,
    pub dimension: u32,
    pub metric: MetricType,
}

/// Reads a vector field's storage and index configuration.
///
/// # Errors
/// Returns an error if zvec cannot read the schema.
#[allow(
    unsafe_code,
    reason = "inspect fields borrowed from the native collection schema"
)]
pub(super) fn vector_field_info(
    collection: &Collection,
    name: &CStr,
) -> Result<Option<VectorFieldInfo>> {
    let mut schema = std::ptr::null_mut();
    // SAFETY: collection owns its live handle; zvec returns an owned schema copy.
    check_error(unsafe { sys::zvec_collection_get_schema(collection.as_raw(), &raw mut schema) })?;
    if schema.is_null() {
        return Err(Error {
            code: ErrorCode::InternalError,
            message: "zvec returned a null collection schema".into(),
        });
    }
    // SAFETY: field and params are borrowed from schema and read before it is freed.
    // Only the owned schema is destroyed; no borrowed pointer escapes this function.
    let info = unsafe {
        let field = sys::zvec_collection_schema_get_vector_field(schema, name.as_ptr());
        let info = if field.is_null() {
            None
        } else {
            let params = sys::zvec_field_schema_get_index_params(field);
            Some(VectorFieldInfo {
                data_type: DataType::from(sys::zvec_field_schema_get_data_type(field)),
                index_type: IndexType::from(sys::zvec_field_schema_get_index_type(field)),
                dimension: sys::zvec_field_schema_get_dimension(field),
                metric: MetricType::from(if params.is_null() {
                    0
                } else {
                    sys::zvec_index_params_get_metric_type(params)
                }),
            })
        };
        sys::zvec_collection_schema_destroy(schema);
        info
    };
    Ok(info)
}

/// Asks zvec to validate index parameters on an in-memory string field.
///
/// # Errors
/// Returns the native schema or analyzer error.
#[allow(unsafe_code, reason = "native field schema validation")]
pub(super) fn validate_text_index(params: &zvec_rust::IndexParams) -> Result<()> {
    // The safe binding exposes index parameters but not field schema validation.
    // SAFETY: the field is owned here, and the borrowed parameters outlive both calls.
    unsafe {
        let field =
            sys::zvec_field_schema_create(c"text".as_ptr(), sys::ZVEC_DATA_TYPE_STRING, false, 0);
        if field.is_null() {
            return Err(Error {
                code: ErrorCode::InternalError,
                message: "failed to create FTS field schema".into(),
            });
        }
        let result = check_error(sys::zvec_field_schema_set_index_params(
            field,
            params.as_raw(),
        ))
        .and_then(|()| check_error(sys::zvec_field_schema_validate(field, std::ptr::null_mut())));
        sys::zvec_field_schema_destroy(field);
        result
    }
}

#[allow(unsafe_code, reason = "native error string ownership")]
fn check_error(code: zvec_error_code_t) -> Result<()> {
    if code == sys::ZVEC_OK {
        return Ok(());
    }
    let message = unsafe {
        let mut c_msg: *mut c_char = std::ptr::null_mut();
        // SAFETY: zvec writes an allocated message or leaves the pointer null.
        sys::zvec_get_last_error(&raw mut c_msg);
        if c_msg.is_null() {
            "unknown error".to_owned()
        } else {
            // SAFETY: `c_msg` is a zvec-allocated C string that must be freed.
            let text = CStr::from_ptr(c_msg).to_string_lossy().into_owned();
            sys::zvec_free(c_msg.cast::<c_void>());
            text
        }
    };
    Err(Error {
        code: ErrorCode::from(code),
        message,
    })
}
