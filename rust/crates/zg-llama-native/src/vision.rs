//! One image projector and embedding context sharing the text model.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::Path,
    ptr::{self, NonNull},
    sync::Arc,
};

use llama_cpp_2::model::LlamaModel;
use llama_cpp_sys_2::llama_model;

const _: () = {
    assert!(size_of::<LlamaModel>() == size_of::<NonNull<llama_model>>());
    assert!(align_of::<LlamaModel>() == align_of::<NonNull<llama_model>>());
};

/// Only failures executing the model may trigger a device fallback.
#[derive(Debug)]
pub enum VisionError {
    Input(String),
    Internal(String),
    Backend(String),
}

// Mirrors zg_vision_result in vision.cpp.
#[repr(C)]
#[derive(Clone, Copy)]
struct NativeResult {
    error: *const c_char,
    kind: u32,
}

unsafe extern "C" {
    fn zg_vision_create(
        model: *mut llama_model,
        projector: *const c_char,
        threads: i32,
        gpu: bool,
        out: *mut *mut c_void,
    ) -> NativeResult;
    fn zg_vision_embed(
        state: *mut c_void,
        rgb: *const u8,
        len: usize,
        width: u32,
        height: u32,
        output: *mut f32,
        output_len: usize,
    ) -> NativeResult;
    fn zg_vision_free(state: *mut c_void);
}

/// The native context borrows the model for its entire lifetime.
pub struct VisionContext {
    state: NonNull<c_void>,
    model: Arc<LlamaModel>,
}

// SAFETY: contexts can move between worker threads. Exclusive access to both
// mutable native resources is required for every inference and destruction.
unsafe impl Send for VisionContext {}

impl VisionContext {
    /// Create an image context under the same registry lock used for text.
    ///
    /// # Errors
    /// The model, projector path or native configuration is invalid.
    pub fn new(
        model: Arc<LlamaModel>,
        projector: &Path,
        threads: i32,
        gpu: bool,
    ) -> Result<Self, VisionError> {
        let path = CString::new(
            projector
                .to_str()
                .ok_or_else(|| VisionError::Internal("Projector path must be UTF-8".into()))?,
        )
        .map_err(|error| VisionError::Internal(error.to_string()))?;
        let mut state = ptr::null_mut();
        // SAFETY: in pinned llama-cpp-2, LlamaModel and its inner Ptr are both
        // repr(transparent) wrappers over NonNull<llama_model>. Copy only that
        // pointer, keeping the owning Arc alive through zg_vision_free. The
        // projector path and output slot are borrowed only for this call.
        unsafe {
            let raw = ptr::from_ref(model.as_ref())
                .cast::<NonNull<llama_model>>()
                .read();
            check(zg_vision_create(
                raw.as_ptr(),
                path.as_ptr(),
                threads,
                gpu,
                &raw mut state,
            ))?;
        }
        Ok(Self {
            state: NonNull::new(state)
                .ok_or_else(|| VisionError::Internal("Missing image context".into()))?,
            model,
        })
    }

    /// Embed one packed RGB8 image.
    ///
    /// # Errors
    /// Dimensions, input data or inference results are invalid.
    pub fn embed(&mut self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<f32>, VisionError> {
        let size = usize::try_from(self.model.n_embd_out())
            .map_err(|e| VisionError::Internal(e.to_string()))?;
        let mut output = vec![0.0; size];
        // SAFETY: self is uniquely borrowed. Both buffers live through the
        // synchronous call, which checks their lengths before accessing them.
        unsafe {
            check(zg_vision_embed(
                self.state.as_ptr(),
                rgb.as_ptr(),
                rgb.len(),
                width,
                height,
                output.as_mut_ptr(),
                output.len(),
            ))?;
        }
        Ok(output)
    }
}

impl Drop for VisionContext {
    fn drop(&mut self) {
        // SAFETY: self owns this context exactly once and still holds the model.
        unsafe { zg_vision_free(self.state.as_ptr()) };
    }
}

unsafe fn check(result: NativeResult) -> Result<(), VisionError> {
    if result.error.is_null() {
        return Ok(());
    }
    // SAFETY: the native bridge only returns static, NUL-terminated errors.
    let message = unsafe { CStr::from_ptr(result.error) }
        .to_string_lossy()
        .into_owned();
    Err(match result.kind {
        1 => VisionError::Input(message),
        2 => VisionError::Backend(message),
        _ => VisionError::Internal(message),
    })
}

#[test]
fn invalid_native_image_is_an_input_failure() {
    // SAFETY: the bridge checks for a missing context before any dereference.
    let result = unsafe {
        check(zg_vision_embed(
            ptr::null_mut(),
            ptr::null(),
            0,
            0,
            0,
            ptr::null_mut(),
            0,
        ))
    };
    assert!(matches!(result, Err(VisionError::Input(_))));
}
