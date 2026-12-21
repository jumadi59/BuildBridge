use super::*;
use std::io::Write;
use std::path::Path;

fn spec() -> ArchiveSpec {
    ArchiveSpec {
        entry: "Fixture.xcodeproj".into(),
        scheme: "Fixture".into(),
        configuration: BuildConfiguration::Release,
        flavor: None,
        derived_data: "tmp/DerivedData".into(),
        archive_path: "out/Fixture.xcarchive".into(),
        marketing_version: "1.2.3".into(),
        build_number: 42,
        signing_team: None,
    }
}

#[test]
fn flavor_selects_the_flavored_configuration_and_is_validated() {
    let a = archive_args(&ArchiveSpec {
        flavor: Some("staging".into()),
        ..spec()
    })
    .unwrap();
    assert!(a.join(" ").contains("-configuration Release-staging "));
    let d = archive_args(&ArchiveSpec {
        flavor: Some("qa_1".into()),
        configuration: BuildConfiguration::Debug,
        ..spec()
    })
    .unwrap();
    assert!(d.join(" ").contains("-configuration Debug-qa_1 "));
    for bad in ["", "-x", "a b", "a=b", "x;y", "$(id)"] {
        assert!(
            archive_args(&ArchiveSpec {
                flavor: Some(bad.into()),
                ..spec()
            })
            .is_err(),
            "{bad}"
        );
    }
}

#[test]
fn archive_args_match_the_design_command() {
    let a = archive_args(&spec()).unwrap();
    assert_eq!(
        a.join(" "),
        "-project Fixture.xcodeproj -scheme Fixture -configuration Release -destination generic/platform=iOS \
         -derivedDataPath tmp/DerivedData -archivePath out/Fixture.xcarchive archive \
         MARKETING_VERSION=1.2.3 CURRENT_PROJECT_VERSION=42"
    );
    let ws = archive_args(&ArchiveSpec {
        entry: "App.xcworkspace".into(),
        ..spec()
    })
    .unwrap();
    assert_eq!(&ws[..2], ["-workspace", "App.xcworkspace"]);
    let dbg = archive_args(&ArchiveSpec {
        configuration: BuildConfiguration::Debug,
        ..spec()
    })
    .unwrap();
    assert!(dbg.contains(&"Debug".to_string()));
}

#[test]
fn archive_args_reject_dangerous_values() {
    for (what, s) in [
        (
            "entry ext",
            ArchiveSpec {
                entry: "Fixture".into(),
                ..spec()
            },
        ),
        (
            "entry traversal",
            ArchiveSpec {
                entry: "../x.xcodeproj".into(),
                ..spec()
            },
        ),
        (
            "entry abs",
            ArchiveSpec {
                entry: "/abs/x.xcodeproj".into(),
                ..spec()
            },
        ),
        (
            "scheme option",
            ArchiveSpec {
                scheme: "-exportArchive".into(),
                ..spec()
            },
        ),
        (
            "scheme eq",
            ArchiveSpec {
                scheme: "A=B".into(),
                ..spec()
            },
        ),
        (
            "scheme ctrl",
            ArchiveSpec {
                scheme: "A\nB".into(),
                ..spec()
            },
        ),
        (
            "scheme empty",
            ArchiveSpec {
                scheme: String::new(),
                ..spec()
            },
        ),
        (
            "version",
            ArchiveSpec {
                marketing_version: "1.0 CODE_SIGN_IDENTITY=x".into(),
                ..spec()
            },
        ),
        (
            "version dots",
            ArchiveSpec {
                marketing_version: "1..2".into(),
                ..spec()
            },
        ),
        (
            "build zero",
            ArchiveSpec {
                build_number: 0,
                ..spec()
            },
        ),
        (
            "archive traversal",
            ArchiveSpec {
                archive_path: "../../out".into(),
                ..spec()
            },
        ),
        (
            "derived option",
            ArchiveSpec {
                derived_data: "-x".into(),
                ..spec()
            },
        ),
    ] {
        assert!(archive_args(&s).is_err(), "{what} should be rejected");
    }
}

#[test]
fn export_args_and_validation() {
    let e = ExportSpec {
        archive_path: "out/A.xcarchive".into(),
        export_path: "out/export".into(),
        options_plist: "tmp/export.plist".into(),
    };
    assert_eq!(
        export_args(&e).unwrap().join(" "),
        "-exportArchive -archivePath out/A.xcarchive -exportPath out/export -exportOptionsPlist tmp/export.plist"
    );
    assert!(
        export_args(&ExportSpec {
            export_path: "/etc".into(),
            ..e.clone()
        })
        .is_err()
    );
    assert!(
        export_args(&ExportSpec {
            options_plist: "-x".into(),
            ..e
        })
        .is_err()
    );
}

#[test]
fn export_plist_contents() {
    let xml = export_options_plist(&ExportOptions {
        signing: SigningStyle::Automatic,
        team_id: Some("ABCDE12345".into()),
    })
    .unwrap();
    let v = plist::Value::from_reader(std::io::Cursor::new(xml.as_bytes())).unwrap();
    let d = v.as_dictionary().unwrap();
    assert_eq!(d["method"].as_string(), Some("app-store-connect"));
    assert_eq!(d["destination"].as_string(), Some("export"));
    assert_eq!(d["manageAppVersionAndBuildNumber"].as_boolean(), Some(false));
    assert_eq!(d["signingStyle"].as_string(), Some("automatic"));
    assert_eq!(d["teamID"].as_string(), Some("ABCDE12345"));
    let no_team = export_options_plist(&ExportOptions {
        signing: SigningStyle::Manual,
        team_id: None,
    })
    .unwrap();
    assert!(!no_team.contains("teamID") && no_team.contains("manual"));
    assert!(
        export_options_plist(&ExportOptions {
            signing: SigningStyle::Automatic,
            team_id: Some("bad</string>".into())
        })
        .is_err()
    );
}

// ------------------------------------------------------------------ IPA

fn info_plist(bundle: &str, version: &str, build: &str) -> Vec<u8> {
    let mut d = plist::Dictionary::new();
    d.insert("CFBundleIdentifier".into(), bundle.into());
    d.insert("CFBundleShortVersionString".into(), version.into());
    d.insert("CFBundleVersion".into(), build.into());
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &plist::Value::Dictionary(d)).unwrap();
    out
}

fn make_ipa(dir: &Path, entries: &[(&str, Vec<u8>)]) -> std::path::PathBuf {
    let path = dir.join("app.ipa");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for (name, data) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
    path
}

fn good_entries(bundle: &str, version: &str, build: &str) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("Payload/Fixture.app/Info.plist", info_plist(bundle, version, build)),
        ("Payload/Fixture.app/_CodeSignature/CodeResources", b"x".to_vec()),
        ("Payload/Fixture.app/embedded.mobileprovision", b"x".to_vec()),
        ("Payload/Fixture.app/Fixture", b"bin".to_vec()),
    ]
}

fn expect() -> IpaExpectation {
    IpaExpectation {
        bundle_id: "com.example.fixture".into(),
        version: "1.0.0".into(),
        build: "7".into(),
    }
}

#[test]
fn verifies_a_good_ipa() {
    let d = tempfile::tempdir().unwrap();
    let p = make_ipa(d.path(), &good_entries("com.example.fixture", "1.0.0", "7"));
    let info = verify_ipa(&p, &expect()).unwrap();
    assert_eq!(info.bundle_id, "com.example.fixture");
    assert_eq!(info.app_dir, "Payload/Fixture.app/");
    assert!(info.has_code_signature && info.has_provisioning_profile);
}

#[test]
fn rejects_mismatches_and_missing_parts() {
    let d = tempfile::tempdir().unwrap();
    let case = |entries: Vec<(&str, Vec<u8>)>| {
        verify_ipa(&make_ipa(d.path(), &entries), &expect())
            .unwrap_err()
            .to_string()
    };
    assert!(case(good_entries("com.other", "1.0.0", "7")).contains("bundle id"));
    assert!(case(good_entries("com.example.fixture", "2.0.0", "7")).contains("version"));
    assert!(case(good_entries("com.example.fixture", "1.0.0", "8")).contains("build number"));
    let mut no_sig = good_entries("com.example.fixture", "1.0.0", "7");
    no_sig.retain(|(n, _)| !n.contains("_CodeSignature"));
    assert!(case(no_sig).contains("not code signed"));
    let mut no_prov = good_entries("com.example.fixture", "1.0.0", "7");
    no_prov.retain(|(n, _)| !n.contains("mobileprovision"));
    assert!(case(no_prov).contains("mobileprovision"));
    assert!(case(vec![("readme.txt", b"x".to_vec())]).contains("Payload"));
    assert!(case(vec![("Payload/A.app/x", b"x".to_vec())]).contains("Info.plist"));
    assert!(case(vec![("Payload/A.app/Info.plist", b"not a plist".to_vec())]).contains("unreadable"));
    assert!(case(vec![("Payload/../evil.app/Info.plist", vec![])]).contains("unsafe"));
}

#[test]
fn rejects_non_zip_and_oversized_plist() {
    let d = tempfile::tempdir().unwrap();
    let junk = d.path().join("junk.ipa");
    std::fs::write(&junk, b"definitely not a zip").unwrap();
    assert!(verify_ipa(&junk, &expect()).is_err());
    let big = make_ipa(d.path(), &[("Payload/A.app/Info.plist", vec![b' '; 2 * 1024 * 1024])]);
    assert!(verify_ipa(&big, &expect()).unwrap_err().to_string().contains("large"));
}

#[test]
fn auth_args_validate_and_render() {
    let ok = AuthSpec {
        key_path: if cfg!(windows) {
            "C:\\keys\\AuthKey_ABC.p8".into()
        } else {
            "/keys/AuthKey_ABC.p8".into()
        },
        key_id: "ABC123".into(),
        issuer_id: "69a6de80-1234-47e3-e053-5b8c7c11a4d1".into(),
    };
    let args = auth_args(&ok).unwrap();
    assert_eq!(args[0], "-allowProvisioningUpdates");
    assert_eq!(&args[1], "-authenticationKeyPath");
    assert_eq!(&args[3], "-authenticationKeyID");
    assert_eq!(&args[5], "-authenticationKeyIssuerID");
    assert_eq!(args.len(), 7);
    assert!(
        auth_args(&AuthSpec {
            key_path: "relative.p8".into(),
            ..ok.clone()
        })
        .is_err()
    );
    assert!(
        auth_args(&AuthSpec {
            key_id: "-x".into(),
            ..ok.clone()
        })
        .is_err()
    );
    assert!(
        auth_args(&AuthSpec {
            issuer_id: "a b".into(),
            ..ok
        })
        .is_err()
    );
}

#[test]
fn signing_team_appends_team_and_automatic_style_last() {
    let base = archive_args(&spec()).unwrap();
    let a = archive_args(&ArchiveSpec {
        signing_team: Some("ABCDE12345".into()),
        ..spec()
    })
    .unwrap();
    assert_eq!(&a[..base.len()], &base[..], "existing arguments are unchanged");
    assert_eq!(
        &a[base.len()..],
        ["DEVELOPMENT_TEAM=ABCDE12345", "CODE_SIGN_STYLE=Automatic"]
    );
    assert!(
        !base
            .iter()
            .any(|x| x.starts_with("DEVELOPMENT_TEAM") || x.starts_with("CODE_SIGN_STYLE"))
    );
}

#[test]
fn invalid_signing_team_is_rejected() {
    for bad in [
        "abcde12345",
        "ABCDE1234",
        "ABCDE123456",
        "-BCDE12345",
        "ABCDE=2345",
        "ABCDE1234\n",
        "",
    ] {
        assert!(
            archive_args(&ArchiveSpec {
                signing_team: Some(bad.into()),
                ..spec()
            })
            .is_err(),
            "{bad:?}"
        );
    }
}
