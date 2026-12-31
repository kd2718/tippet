use std::sync::Arc;

use arrow_array::ffi::{FFI_ArrowArray, from_ffi};
use arrow_array::ffi_stream::{ArrowArrayStreamReader, FFI_ArrowArrayStream};
use arrow_array::{RecordBatch, StructArray};
use arrow_schema::ffi::FFI_ArrowSchema;
use arrow_schema::{DataType, Schema, SchemaRef};
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyTuple};

use crate::error::SchemaError;

/// Result of importing an Arrow PyCapsule-compatible batch or stream object.
pub enum ImportedArrow {
    Batch(RecordBatch),
    Stream(ArrowArrayStreamReader),
}

fn type_name(obj: &Bound<'_, PyAny>) -> String {
    obj.get_type()
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "<unknown>".to_string())
}

fn expect_capsule<'py>(
    obj: &Bound<'py, PyAny>,
    expected_name: &'static std::ffi::CStr,
    label: &str,
) -> PyResult<std::ptr::NonNull<std::ffi::c_void>> {
    let capsule = obj.cast::<PyCapsule>().map_err(|_| {
        PyTypeError::new_err(format!(
            "expected {label} PyCapsule named '{}', got {}",
            expected_name.to_string_lossy(),
            type_name(obj)
        ))
    })?;

    capsule.pointer_checked(Some(expected_name)).map_err(|_| {
        PyTypeError::new_err(format!(
            "expected {label} PyCapsule named '{}' with non-null pointer",
            expected_name.to_string_lossy()
        ))
    })
}

/// Import an Arrow `SchemaRef` zero-copy from an object implementing `__arrow_c_schema__`.
pub fn import_schema_from_py(obj: &Bound<'_, PyAny>) -> PyResult<SchemaRef> {
    if !obj.hasattr("__arrow_c_schema__")? {
        return Err(PyTypeError::new_err(format!(
            "expected an Arrow schema object implementing __arrow_c_schema__, got {}",
            type_name(obj)
        )));
    }

    let capsule_obj = obj.call_method0("__arrow_c_schema__")?;
    let ptr = expect_capsule(&capsule_obj, c"arrow_schema", "arrow_schema")?;

    // SAFETY: `expect_capsule` verified the capsule name is `arrow_schema` and pointer is non-null.
    // `from_raw` moves the struct out and replaces the capsule contents with an empty schema whose
    // `release` is `None`, preventing double-free when Python destroys the capsule.
    let ffi_schema = unsafe { FFI_ArrowSchema::from_raw(ptr.as_ptr().cast::<FFI_ArrowSchema>()) };
    let schema = Schema::try_from(&ffi_schema)
        .map_err(|err| SchemaError::new_err(format!("failed to import Arrow schema: {err}")))?;
    Ok(Arc::new(schema))
}

/// Import a single `RecordBatch` or an `ArrowArrayStreamReader` zero-copy from an
/// object implementing `__arrow_c_array__` or `__arrow_c_stream__`.
pub fn import_arrow_from_py(obj: &Bound<'_, PyAny>) -> PyResult<ImportedArrow> {
    if obj.hasattr("__arrow_c_array__")? {
        let pair_obj = obj.call_method0("__arrow_c_array__")?;
        let pair = pair_obj.cast::<PyTuple>().map_err(|_| {
            PyTypeError::new_err(format!(
                "__arrow_c_array__() on {} must return a (schema_capsule, array_capsule) 2-tuple",
                type_name(obj)
            ))
        })?;
        if pair.len() != 2 {
            return Err(PyTypeError::new_err(format!(
                "__arrow_c_array__() on {} must return a 2-tuple, got length {}",
                type_name(obj),
                pair.len()
            )));
        }

        let schema_ptr = expect_capsule(&pair.get_item(0)?, c"arrow_schema", "arrow_schema")?;
        let array_ptr = expect_capsule(&pair.get_item(1)?, c"arrow_array", "arrow_array")?;

        // SAFETY: Capsule names and non-null pointers were checked above. Replacing both structs
        // with empty values transfers ownership into Rust so the Python capsule destructors are
        // safe no-ops.
        let (ffi_schema, ffi_array) = unsafe {
            let schema = FFI_ArrowSchema::from_raw(schema_ptr.as_ptr().cast::<FFI_ArrowSchema>());
            let array = std::ptr::replace(
                array_ptr.as_ptr().cast::<FFI_ArrowArray>(),
                FFI_ArrowArray::empty(),
            );
            (schema, array)
        };

        // SAFETY: `ffi_array` and `ffi_schema` originated from the validated matching
        // `__arrow_c_array__` PyCapsule pair extracted above and have exclusive Rust ownership.
        let array_data = unsafe { from_ffi(ffi_array, &ffi_schema) }.map_err(|err| {
            PyTypeError::new_err(format!(
                "failed to import Arrow array from {}: {err}",
                type_name(obj)
            ))
        })?;

        if !matches!(array_data.data_type(), DataType::Struct(_)) {
            return Err(PyTypeError::new_err(format!(
                "expected Arrow struct array representing a RecordBatch from {}, got {}",
                type_name(obj),
                array_data.data_type()
            )));
        }

        let struct_array = StructArray::from(array_data);
        return Ok(ImportedArrow::Batch(RecordBatch::from(&struct_array)));
    }

    if obj.hasattr("__arrow_c_stream__")? {
        let capsule_obj = obj.call_method0("__arrow_c_stream__")?;
        let ptr = expect_capsule(&capsule_obj, c"arrow_array_stream", "arrow_array_stream")?;

        // SAFETY: `expect_capsule` verified the capsule name is `arrow_array_stream` and pointer
        // is non-null. `FFI_ArrowArrayStream::from_raw` moves ownership into Rust and leaves an
        // empty stream in the capsule so its destructor is a no-op.
        let ffi_stream = unsafe {
            FFI_ArrowArrayStream::from_raw(ptr.as_ptr().cast::<FFI_ArrowArrayStream>())
        };
        let reader = ArrowArrayStreamReader::try_new(ffi_stream).map_err(|err| {
            PyTypeError::new_err(format!(
                "failed to import Arrow stream from {}: {err}",
                type_name(obj)
            ))
        })?;
        return Ok(ImportedArrow::Stream(reader));
    }

    Err(PyTypeError::new_err(format!(
        "source yielded non-Arrow object of type {}; expected an object implementing __arrow_c_stream__ or __arrow_c_array__",
        type_name(obj)
    )))
}
