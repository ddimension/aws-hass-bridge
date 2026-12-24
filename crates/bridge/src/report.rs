//! Output of `ha-setup` and `doctor`: one line per item, `OK|CREATE|WARN|FAIL <text>`.

#[derive(Default)]
pub struct Report {
    pub fails: usize,
    pub warns: usize,
}

impl Report {
    fn line(&mut self, level: &str, text: &str) {
        println!("{level} {text}");
    }
    pub fn ok(&mut self, text: impl AsRef<str>) {
        self.line("OK", text.as_ref());
    }
    pub fn create(&mut self, text: impl AsRef<str>) {
        self.line("CREATE", text.as_ref());
    }
    pub fn warn(&mut self, text: impl AsRef<str>) {
        self.warns += 1;
        self.line("WARN", text.as_ref());
    }
    pub fn fail(&mut self, text: impl AsRef<str>) {
        self.fails += 1;
        self.line("FAIL", text.as_ref());
    }
    /// Exit code of the command.
    pub fn exit_code(&self) -> std::process::ExitCode {
        if self.fails > 0 {
            std::process::ExitCode::from(1)
        } else {
            std::process::ExitCode::SUCCESS
        }
    }
}
