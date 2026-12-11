/// Owned UTF-16 `cef_string_t`.
///
/// Pass it to CEF functions that take `const cef_string_t*` with [`CefString::raw`]. CEF copies
/// such inputs, so the `CefString` only has to outlive the call.
pub struct CefString {
    raw: libcef_sys::cef_string_t,
    /// Buffer that `raw.str_` points to. Holds `raw.length` UTF-16 code units followed by a NUL
    /// terminator. `cef_string_t` is length-based, so interior NULs are passed through as is.
    _data: Vec<u16>,
}

impl CefString {
    pub fn new(s: &str) -> Self {
        let mut data: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        let raw = libcef_sys::cef_string_utf16_t {
            length: data.len() - 1,
            str_: data.as_mut_ptr(),
            dtor: None,
        };
        Self { raw, _data: data }
    }

    pub fn raw(&self) -> &libcef_sys::cef_string_t {
        &self.raw
    }

    /// Copies `s` into `output`, which CEF owns and frees, e.g. an out-parameter of a callback.
    ///
    /// # Safety
    /// `output` must point to a valid `cef_string_t`.
    pub unsafe fn write_to(s: &str, output: *mut libcef_sys::cef_string_t) {
        let s = Self::new(s);
        unsafe {
            libcef_sys::cef_string_utf16_set(s.raw.str_, s.raw.length, output, true as i32);
        }
    }

    /// Returns Rust's `String` from UTF-16 `cef_string_t`. Invalid UTF-16 is replaced with
    /// U+FFFD. If `ptr` is null, empty string is returned
    pub fn from_raw(ptr: *const libcef_sys::cef_string_t) -> String {
        if ptr.is_null() {
            return String::new();
        }

        unsafe {
            let cef_str = *ptr;
            if cef_str.str_.is_null() || cef_str.length == 0 {
                return String::new();
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(cef_str.str_, cef_str.length))
        }
    }

    pub fn from_userfree(ptr: libcef_sys::cef_string_userfree_utf16_t) -> String {
        let cef_string = CefString::from_raw(ptr);
        if !ptr.is_null() {
            unsafe {
                // `CefString:from_raw` creates a string copy so it's safe to free the memory
                libcef_sys::cef_string_userfree_utf16_free(ptr);
            }
        }

        cef_string
    }

    /// Creates a new empty `cef_string_t`
    pub fn empty_raw() -> libcef_sys::cef_string_t {
        unsafe { std::mem::zeroed() }
    }
}

#[cfg(test)]
mod tests {
    use super::CefString;

    #[test]
    fn length_is_in_utf16_code_units() {
        let s = CefString::new("żółw🐢");
        assert_eq!(s.raw().length, "żółw🐢".encode_utf16().count());
        assert_eq!(CefString::from_raw(s.raw()), "żółw🐢");
    }

    #[test]
    fn interior_nul_round_trips() {
        let s = CefString::new("a\0b");
        assert_eq!(s.raw().length, 3);
        assert_eq!(CefString::from_raw(s.raw()), "a\0b");
    }

    #[test]
    fn empty_and_null() {
        assert_eq!(CefString::from_raw(CefString::new("").raw()), "");
        assert_eq!(CefString::from_raw(&CefString::empty_raw()), "");
        assert_eq!(CefString::from_raw(std::ptr::null()), "");
    }
}
