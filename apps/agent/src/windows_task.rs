//! Task Scheduler definition that keeps `jbb-agent` running on a Windows worker.
//!
//! The agent must run as the interactive user (Unity, the Android SDK and the DPAPI-protected keystores
//! all belong to that user's profile), so the task starts at that user's logon with an interactive token
//! and a least-privilege run level, and is restarted when it fails. This module only renders XML and
//! guidance text: nothing is installed, no firewall rule is changed (see `install-task`).

// A console program started by Task Scheduler gets a console window, and Task Scheduler 1.2 cannot start it
// hidden (`<Hidden>` only hides the task in the UI). Closing that window would end the process, so the task
// passes `--ignore-console-close`; Windows may still terminate a console process some seconds after its window
// closes, in which case restart-on-failure starts it again. Minimise the window rather than closing it.

/// Name the task is registered under.
pub const TASK_NAME: &str = "JumboxBuildBridge Agent";

pub struct WindowsTask<'a> {
    /// `DOMAIN\user` (or `MACHINE\user`) the task runs as.
    pub user: &'a str,
    /// Absolute path of `jbb-agent.exe`.
    pub binary: &'a str,
    /// The managed data root.
    pub root: &'a str,
    /// A specific LAN or VPN address and port (never a wildcard; see `network mode` in the manual).
    pub listen: &'a str,
    /// File the agent appends its log to (a scheduled task has no console).
    pub log_file: &'a str,
    /// Extra arguments appended to `run`.
    pub extra_args: &'a [String],
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// One argument as `CommandLineToArgvW` reads it back: quoted when it holds a space, tab or quote, with
/// quotes escaped and backslashes before a quote doubled.
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return a.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

impl WindowsTask<'_> {
    /// The `Arguments` line of the action.
    pub fn arguments(&self) -> String {
        let mut args = vec![
            "--root".to_string(),
            self.root.to_string(),
            "--log-file".to_string(),
            self.log_file.to_string(),
            "run".to_string(),
            "--listen".to_string(),
            self.listen.to_string(),
            // The task's console must not be able to stop the worker by being closed.
            "--ignore-console-close".to_string(),
        ];
        args.extend(self.extra_args.iter().cloned());
        args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ")
    }

    /// Task Scheduler 1.2 XML for `schtasks /create /xml`.
    pub fn render(&self) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Jumbox Build Bridge build worker (jbb-agent). Starts at logon and restarts on failure.</Description>
    <URI>\{name}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{binary}</Command>
      <Arguments>{args}</Arguments>
      <WorkingDirectory>{root}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
            name = esc(TASK_NAME),
            user = esc(self.user),
            binary = esc(self.binary),
            args = esc(&self.arguments()),
            root = esc(self.root),
        )
    }

    /// The file `schtasks /create /xml` reads: UTF-16 little endian with a byte order mark.
    pub fn render_utf16(&self) -> Vec<u8> {
        let mut out = vec![0xFF, 0xFE];
        for unit in self.render().encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }
}

/// Install and firewall guidance (printed, never executed).
pub fn guidance(xml_path: &str, binary: &str, listen: &str) -> String {
    let port = listen.rsplit(':').next().unwrap_or("7878");
    format!(
        "To install (a normal PowerShell, as the user who owns the Android SDK and the keystores):\n\
         \x20   schtasks /create /tn \"{TASK_NAME}\" /xml \"{xml_path}\"\n\
         To remove it: schtasks /delete /tn \"{TASK_NAME}\" /f\n\
         \n\
         Firewall (an elevated PowerShell, once). Allow only the Mac, only on private networks:\n\
         \x20   New-NetFirewallRule -DisplayName \"JBB agent\" -Direction Inbound -Action Allow -Protocol TCP \
         -LocalPort {port} -Profile Private -RemoteAddress <the Mac's IP or subnet> -Program \"{binary}\"\n\
         \n\
         Notes: the agent serves exactly on {listen}. Windows has no network detection, so it never closes by itself; \
         `jbb-agent mode set travel` closes it, and stopping the task ends it. The task runs only while the user is \
         logged on (the Android toolchains and DPAPI keystores belong to that profile); enable automatic logon or keep \
         the session open on a headless worker.\n\n\
         Console: Task Scheduler cannot start a console program hidden, so the task shows a console window. Minimise it, do \
         not close it: the task passes --ignore-console-close, but Windows may still end a console process some seconds after \
         its window closes (the task then restarts it). Ctrl+C, logoff and shutdown stop the agent in an orderly way.\n\n\
         Address: if {listen} stops existing (DHCP lease or VPN changed) the agent keeps retrying that same address only, logs \
         an error once a minute and reports network_mode `address-unavailable`; it never rebinds elsewhere. Reconnect the \
         network, or re-run install-task with the new address and `jbb worker set-url` on the client. `--listen 0.0.0.0:<port>` \
         works with `jbb-agent run` but exposes the API on every network (public ones too) and logs a warning; install-task \
         refuses it.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(extra: &[String]) -> WindowsTask<'_> {
        WindowsTask {
            user: r"DESKTOP-1\dev&test",
            binary: r"C:\Program Files\JBB\jbb-agent.exe",
            root: r"C:\Users\Test User\AppData\Local\JumboxBuildBridge",
            listen: "192.168.1.20:7878",
            log_file: r"C:\Users\Test User\AppData\Local\JumboxBuildBridge\logs\agent.log",
            extra_args: extra,
        }
    }

    #[test]
    fn arguments_are_quoted_the_way_windows_reads_them() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(r"C:\a b\c"), r#""C:\a b\c""#);
        assert_eq!(quote_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(""), r#""""#);
        let extra = vec!["--backup-dir".to_string(), r"D:\Backup dir".to_string()];
        let args = task(&extra).arguments();
        assert!(args.starts_with(r#"--root "C:\Users\Test User\AppData\Local\JumboxBuildBridge" --log-file "#));
        assert!(
            args.ends_with(r#"run --listen 192.168.1.20:7878 --ignore-console-close --backup-dir "D:\Backup dir""#)
        );
    }

    #[test]
    fn the_task_starts_at_logon_for_the_interactive_user_and_restarts_on_failure() {
        let xml = task(&[]).render();
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<RestartOnFailure>"));
        assert!(xml.contains("<Count>999</Count>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        // Values are escaped, so a user or path with markup characters cannot break out of the element.
        assert!(xml.contains(r"<UserId>DESKTOP-1\dev&amp;test</UserId>"));
        assert!(xml.contains(r"<Command>C:\Program Files\JBB\jbb-agent.exe</Command>"));
        assert!(!xml.contains("dev&test"));
        // No secret and no shell: the action is the agent binary itself.
        assert!(!xml.contains("cmd.exe"));
    }

    /// Text of `<Exec>`'s direct children, parsed with a real XML parser (also proves the document is well formed).
    fn exec_children(xml: &str) -> std::collections::HashMap<String, String> {
        use quick_xml::events::Event;
        let body = xml.split_once("?>").map_or(xml, |(_, b)| b);
        let mut r = quick_xml::Reader::from_str(body);
        let (mut path, mut out) = (Vec::<String>::new(), std::collections::HashMap::<String, String>::new());
        loop {
            match r.read_event().expect("well-formed XML") {
                Event::Start(e) => path.push(e.local_name().as_ref().to_string()),
                Event::End(_) => {
                    path.pop();
                }
                Event::Text(t) if path.len() >= 2 && path[path.len() - 2] == "Exec" => {
                    out.entry(path[path.len() - 1].clone()).or_default().push_str(&t);
                }
                Event::GeneralRef(r) if path.len() >= 2 && path[path.len() - 2] == "Exec" => {
                    let c = match &*r {
                        "amp" => "&",
                        "lt" => "<",
                        "gt" => ">",
                        "quot" => "\"",
                        other => panic!("unexpected entity {}", other),
                    };
                    out.entry(path[path.len() - 1].clone()).or_default().push_str(c);
                }
                Event::Eof => break,
                _ => {}
            }
        }
        out
    }

    #[test]
    fn the_action_starts_in_the_data_root_and_ignores_a_console_close() {
        let xml = task(&[]).render();
        let exec = exec_children(&xml);
        // Relative paths in the arguments resolve against the data root, not C:\Windows\System32.
        assert_eq!(
            exec["WorkingDirectory"],
            r"C:\Users\Test User\AppData\Local\JumboxBuildBridge"
        );
        assert_eq!(exec["Command"], r"C:\Program Files\JBB\jbb-agent.exe");
        assert!(
            exec["Arguments"].contains(" --ignore-console-close"),
            "{}",
            exec["Arguments"]
        );
        // A working directory with markup characters is escaped, not injected.
        let t = WindowsTask {
            root: r"C:\a&b\<x>",
            ..task(&[])
        };
        assert_eq!(exec_children(&t.render())["WorkingDirectory"], r"C:\a&b\<x>");
        // The flag precedes the caller's extra arguments, which stay last.
        let extra = vec!["--adapter".to_string(), "kmp-android".to_string()];
        assert!(
            task(&extra)
                .arguments()
                .ends_with(" --ignore-console-close --adapter kmp-android")
        );
    }

    #[test]
    fn the_utf16_file_has_a_byte_order_mark_and_round_trips() {
        let t = task(&[]);
        let bytes = t.render_utf16();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), t.render());
    }

    #[test]
    fn the_guidance_names_the_task_the_port_and_the_never_closes_caveat() {
        let g = guidance(r"C:\x\task.xml", r"C:\jbb\jbb-agent.exe", "192.168.1.20:7878");
        assert!(g.contains("schtasks /create"));
        assert!(g.contains("-LocalPort 7878"));
        assert!(g.contains("-Profile Private"));
        assert!(g.contains("never closes by itself"));
        assert!(g.contains("--ignore-console-close") && g.contains("address-unavailable") && g.contains("0.0.0.0"));
    }
}
