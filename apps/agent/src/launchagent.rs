//! Generates the macOS LaunchAgent property list that keeps `jbb-agent` running
//! in the logged-in user's session (required for Keychain / Xcode access).

pub const LABEL: &str = "dev.jumbox.jbb-agent";

pub struct LaunchAgent<'a> {
    pub binary: &'a str,
    pub root: &'a str,
    pub listen: &'a str,
    pub extra_args: &'a [String],
    pub log_dir: &'a str,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

impl LaunchAgent<'_> {
    pub fn render(&self) -> String {
        let mut args = vec![
            self.binary.to_owned(),
            "--root".into(),
            self.root.to_owned(),
            "run".into(),
            "--listen".into(),
            self.listen.to_owned(),
        ];
        args.extend(self.extra_args.iter().cloned());
        let args: String = args
            .iter()
            .map(|a| format!("        <string>{}</string>\n", esc(a)))
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{logs}/agent.out.log</string>
    <key>StandardErrorPath</key>
    <string>{logs}/agent.err.log</string>
</dict>
</plist>
"#,
            label = LABEL,
            args = args,
            logs = esc(self.log_dir),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_escaped_valid_plist() {
        let extra = vec!["--backup-dir".to_owned(), "/Volumes/A&B/backup".to_owned()];
        let xml = LaunchAgent {
            binary: "/usr/local/bin/jbb-agent",
            root: "/Users/demo/Library/Application Support/JBB",
            listen: "0.0.0.0:7878",
            extra_args: &extra,
            log_dir: "/Users/demo/Library/Logs/JBB",
        }
        .render();
        assert!(xml.contains("<string>dev.jumbox.jbb-agent</string>"));
        assert!(xml.contains("<string>/Volumes/A&amp;B/backup</string>"));
        assert!(xml.contains("<key>KeepAlive</key>"));
        let parsed: plist::Value = plist::from_bytes(xml.as_bytes()).expect("valid plist");
        let dict = parsed.as_dictionary().expect("dict");
        let args = dict.get("ProgramArguments").and_then(|v| v.as_array()).expect("args");
        assert_eq!(args.len(), 8);
        assert_eq!(args[3].as_string(), Some("run"));
    }
}
