//! Owner-only protection on Windows.
//!
//! A protected DACL (inheritance removed) granting only the current user, SYSTEM and the local
//! Administrators group. Applied and verified with the system `icacls` and `whoami` (resolved from
//! System32, never via PATH); verification reads the SDDL back (`icacls /save`), which is
//! locale-independent because it only contains SIDs and well-known aliases.

#![cfg_attr(not(windows), allow(dead_code))]

/// Parsed view of a DACL in SDDL form.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DaclReport {
    pub protected: bool,
    /// Trustees of allow entries that are not on the allow-list.
    pub foreign: Vec<String>,
}

const ALWAYS_ALLOWED: [&str; 8] = ["SY", "S-1-5-18", "BA", "S-1-5-32-544", "CO", "S-1-3-0", "OW", "S-1-3-4"];

/// SDDL prints some account SIDs as two-letter aliases: the built-in Administrator account (RID 500, which is the
/// account GitHub's Windows runners run as) appears as `LA` and the built-in Guest (RID 501) as `LG`. The user's own
/// SID, when it is one of those accounts, therefore shows up under its alias and must count as the user.
fn is_alias_of_user(trustee: &str, user_sid: &str) -> bool {
    let rid = user_sid.rsplit('-').next().unwrap_or("");
    (trustee.eq_ignore_ascii_case("LA") && rid == "500") || (trustee.eq_ignore_ascii_case("LG") && rid == "501")
}

/// Analyses the `D:` part of an SDDL string. `user_sid` is the one extra allowed trustee.
pub(crate) fn analyse_sddl(sddl: &str, user_sid: &str) -> DaclReport {
    let Some(start) = sddl.find("D:") else {
        return DaclReport {
            protected: false,
            foreign: vec!["(no DACL)".into()],
        };
    };
    let dacl = &sddl[start + 2..];
    let dacl = dacl.split("S:").next().unwrap_or(dacl);
    let flags_end = dacl.find('(').unwrap_or(dacl.len());
    let protected = dacl[..flags_end].contains('P');
    let mut foreign = Vec::new();
    for ace in dacl[flags_end..].split('(').skip(1) {
        let ace = ace.trim_end_matches(')');
        let fields: Vec<&str> = ace.split(';').collect();
        if fields.len() < 6 {
            foreign.push("(unparsable entry)".into());
            continue;
        }
        let kind = fields[0];
        // Deny entries can only narrow access.
        if kind == "D" || kind == "OD" {
            continue;
        }
        let trustee = fields[5];
        let ok = trustee.eq_ignore_ascii_case(user_sid)
            || is_alias_of_user(trustee, user_sid)
            || ALWAYS_ALLOWED.iter().any(|a| a.eq_ignore_ascii_case(trustee));
        if !ok {
            foreign.push(trustee.to_string());
        }
    }
    DaclReport { protected, foreign }
}

#[cfg(windows)]
pub(crate) use imp::{explain, is_owner_only, restrict};

#[cfg(windows)]
mod imp {
    use super::analyse_sddl;
    use crate::exec::{run, system32};
    use std::io;
    use std::path::Path;
    use std::process::Command;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(30);

    fn other(msg: impl Into<String>) -> io::Error {
        io::Error::other(msg.into())
    }

    /// SID of the user running this process (cached).
    pub(super) fn current_user_sid() -> io::Result<&'static str> {
        static SID: OnceLock<Option<String>> = OnceLock::new();
        let sid = SID.get_or_init(|| {
            let mut cmd = Command::new(system32("whoami.exe"));
            cmd.args(["/user", "/fo", "csv", "/nh"]);
            let out = run(cmd, None, TIMEOUT).ok().filter(|o| o.success)?;
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let sid = text.trim().rsplit(',').next()?.trim().trim_matches('"').to_string();
            sid.starts_with("S-1-").then_some(sid)
        });
        sid.as_deref()
            .ok_or_else(|| other("cannot determine the current user SID"))
    }

    fn icacls(args: &[&std::ffi::OsStr]) -> io::Result<crate::exec::Output> {
        let mut cmd = Command::new(system32("icacls.exe"));
        cmd.args(args);
        run(cmd, None, TIMEOUT)
    }

    /// Replaces the ACL of `path` with a protected one for user, SYSTEM and Administrators.
    pub(crate) fn restrict(path: &Path, is_dir: bool) -> io::Result<()> {
        let user = format!("*{}", current_user_sid()?);
        let perm = if is_dir { "(OI)(CI)F" } else { "F" };
        let grants: Vec<String> = [user.as_str(), "*S-1-5-18", "*S-1-5-32-544"]
            .iter()
            .map(|sid| format!("{sid}:{perm}"))
            .collect();
        // Drop explicit entries first, then cut inheritance and grant.
        let p = path.as_os_str();
        let r = icacls(&[p, "/reset".as_ref()])?;
        if !r.success {
            return Err(other("icacls /reset failed"));
        }
        let mut args: Vec<&std::ffi::OsStr> = vec![p, "/inheritance:r".as_ref()];
        for g in &grants {
            args.push("/grant:r".as_ref());
            args.push(g.as_ref());
        }
        let r = icacls(&args)?;
        if r.success {
            Ok(())
        } else {
            Err(other("icacls could not restrict the ACL"))
        }
    }

    /// Whether `path` has a protected DACL naming only the user, SYSTEM and Administrators.
    pub(crate) fn is_owner_only(path: &Path) -> io::Result<bool> {
        let report = report(path)?;
        Ok(report.protected && report.foreign.is_empty())
    }

    /// A short account of what is wrong with the ACL of `path`: inheritance and the unexpected trustees.
    pub(crate) fn explain(path: &Path) -> io::Result<String> {
        let r = report(path)?;
        Ok(format!(
            "inheritance cut: {}; unexpected trustees: {:?}",
            r.protected, r.foreign
        ))
    }

    fn report(path: &Path) -> io::Result<super::DaclReport> {
        static N: AtomicU32 = AtomicU32::new(0);
        let tmp = std::env::temp_dir().join(format!(
            "jbb-acl-{}-{}.txt",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let r = icacls(&[path.as_os_str(), "/save".as_ref(), tmp.as_os_str()]);
        let bytes = std::fs::read(&tmp);
        let _ = std::fs::remove_file(&tmp);
        if !r?.success {
            return Err(other("icacls could not read the ACL"));
        }
        let text = decode(&bytes?);
        let sddl = text
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .ok_or_else(|| other("unexpected icacls output"))?;
        Ok(analyse_sddl(sddl, current_user_sid()?))
    }

    fn decode(bytes: &[u8]) -> String {
        // icacls writes UTF-16LE, usually without a BOM.
        let bom = bytes.starts_with(&[0xFF, 0xFE]);
        if bom || bytes.get(1) == Some(&0) {
            let body = if bom { &bytes[2..] } else { bytes };
            let units: Vec<u16> = body.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn accepts_a_protected_owner_only_dacl() {
        let sddl = format!("O:BAG:DUD:PAI(A;;FA;;;{USER})(A;;FA;;;SY)(A;;FA;;;BA)");
        assert_eq!(
            analyse_sddl(&sddl, USER),
            DaclReport {
                protected: true,
                foreign: vec![]
            }
        );
    }

    #[test]
    fn the_builtin_administrator_account_counts_as_the_user_under_its_alias() {
        // icacls /save prints RID 500 as LA: this is how a GitHub Windows runner's own account appears.
        let admin = "S-1-5-21-1-2-3-500";
        let sddl = "O:BAG:DUD:PAI(A;;FA;;;LA)(A;;FA;;;SY)(A;;FA;;;BA)";
        assert_eq!(
            analyse_sddl(sddl, admin),
            DaclReport {
                protected: true,
                foreign: vec![]
            }
        );
        // ...but only for the account that really is RID 500: another user does not inherit LA.
        let r = analyse_sddl(sddl, "S-1-5-21-1-2-3-1001");
        assert_eq!(r.foreign, vec!["LA".to_string()]);
        // Guest is never allowed by default.
        let r = analyse_sddl("D:P(A;;FA;;;LG)", admin);
        assert_eq!(r.foreign, vec!["LG".to_string()]);
    }

    #[test]
    fn flags_users_everyone_and_inherited_acls() {
        for trustee in ["BU", "WD", "AU", "S-1-5-32-545", "S-1-1-0", "S-1-5-21-1-2-3-1002"] {
            let sddl = format!("O:BAD:PAI(A;;FA;;;{USER})(A;;0x1200a9;;;{trustee})");
            let r = analyse_sddl(&sddl, USER);
            assert_eq!(r.foreign, vec![trustee.to_string()], "{trustee}");
        }
        // Not protected: ACEs would be inherited from a parent.
        let r = analyse_sddl(&format!("O:BAD:AI(A;;FA;;;{USER})"), USER);
        assert!(!r.protected);
        // Deny entries and the SACL do not count.
        let r = analyse_sddl(&format!("D:P(D;;FA;;;BU)(A;;FA;;;{USER})S:(AU;SA;FA;;;WD)"), USER);
        assert!(r.protected && r.foreign.is_empty(), "{r:?}");
    }
}
