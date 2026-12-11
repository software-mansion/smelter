use crate::cef_string::CefString;

/// Wrapper over [`libcef_sys::cef_command_line_t`].
/// Each process is configured via arguments passed to executable.
/// [`CommandLine`] can be used to programmatically interact with those arguments.
/// [List of possible command line arguments](https://peter.sh/experiments/chromium-command-line-switches/)
pub struct CommandLine(pub(crate) *mut libcef_sys::cef_command_line_t);

impl CommandLine {
    pub fn append_switch(&mut self, name: &str) {
        let name = CefString::new(name);
        unsafe {
            let cmd = &mut *self.0;
            let append_switch = cmd.append_switch.unwrap();
            append_switch(self.0, name.raw());
        }
    }

    pub fn append_switch_with_value(&mut self, name: &str, value: &str) {
        let name = CefString::new(name);
        let value = CefString::new(value);
        unsafe {
            let cmd = &mut *self.0;
            let append_switch_with_value = cmd.append_switch_with_value.unwrap();
            append_switch_with_value(self.0, name.raw(), value.raw());
        }
    }

    pub fn has_switch(&self, name: &str) -> bool {
        let name = CefString::new(name);
        unsafe {
            let cmd = &mut *self.0;
            let has_switch = cmd.has_switch.unwrap();
            has_switch(self.0, name.raw()) == 1
        }
    }
}
