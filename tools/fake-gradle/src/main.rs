//! Test double for the Android build toolchain. One binary plays every tool the Android adapter runs; the
//! argument vector tells which one it is. It validates argument vectors strictly and writes files in the formats the
//! adapter parses, so the adapter's wiring can be tested without a JDK, Gradle or the Android SDK. It is NOT Gradle.
//!
//! * `java ... org.gradle.wrapper.GradleWrapperMain <gradle args>`: needs the wrapper jar in the working
//!   directory, strict flags, an init script that holds no secret, and no secret in argv. Writes
//!   `<module>/build/outputs/{bundle,apk,mapping}/...` with canned artifacts.
//! * `java -jar bundletool.jar dump manifest --bundle=<aab>` and `java -jar apksigner.jar verify --print-certs <apk>`.
//! * `aapt2 dump badging <apk>`.
//! * `keytool -printcert -jarfile <file>` and `keytool -list -rfc ...` (the certificate below).
//!
//! The artifacts are zip files with `FAKE-MANIFEST.json` (package, versionCode, versionName) and, when signed,
//! `FAKE-SIGNATURE.json` (signer SHA-256 and owner).
//!
//! Behaviour switches come from `FakeGradleMode.txt` in the working directory (space separated tokens):
//! `fail`, `wrongcode`, `wrongname`, `wrongpackage`, `unsigned`, `debugsigned`, `wrongsigner`, `nomapping`,
//! `twoapk`, `hang` (never finishes: a build to cancel), `signer=<hex>`, `package=<id>`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The certificate `keytool -list -rfc` prints, and its SHA-256: what a "keystore" added with this fake holds.
const CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIDBTCCAe2gAwIBAgIIWyM3mJgv8jQwDQYJKoZIhvcNAQEMBQAwMDEUMBIGA1UE
ChMLSnVtYm94IFRlc3QxGDAWBgNVBAMTD0pCQiBGYWtlIFVwbG9hZDAgFw0yNjEy
MTcwNDQxMjBaGA8yMTI2MTEyMzA0NDEyMFowMDEUMBIGA1UEChMLSnVtYm94IFRl
c3QxGDAWBgNVBAMTD0pCQiBGYWtlIFVwbG9hZDCCASIwDQYJKoZIhvcNAQEBBQAD
ggEPADCCAQoCggEBAJQ9gy9kdx0HHORa/Ubvvs4oobi/KKMY3nYbWSXbd66MWEHu
0mB5+mOzKtErfPOTz7I0+RU0FvvdP6YXO1Cg0N8t/WnK72Hwygz+0rrvMkeOuaSY
H2vRCONJp5466IJDiv4F0ixJiq6BDy9iMG7Xm2iTKaK6UKAjvr50ng0VnH9b+yoR
T4Zp3wnlKD3SA4kvAVkIMYYZ4wpq3LrtaqFTtOqlOQpj/4CUtmnMG0kqQZ20ByKF
xZGvlGxuGFXJrMvMXvgi9vSqYtOCfE0q6Qp6ebtTUlb9brkS5D7jCTUNu9E8TvcA
IT2RT3zEcZ6JpiVRHXzdoQnLS/6cXXdmJ9CUmncCAwEAAaMhMB8wHQYDVR0OBBYE
FCabt1hFqvtxY8gQRTkrKMR/MPUkMA0GCSqGSIb3DQEBDAUAA4IBAQAZMvFo1zra
h5MYFMNTxsbMtezIqoytXf1a1D3fdFG95Y5piIO5CSGQ13QEISbQySkFyn2wMcX4
QtRrA6BxnFQoeyYs6oN/+omNEm19oXzBhtwWpSZgUX3A4B6FVxyWHTx+EUlGJEpY
Fsci0+rJEsA0VwvEgWnGRbKBw01vcEPH1sFOgMF9wWgxFniQIF17Lan/hiwtWzxA
AqAraC6JKeCmzh9WuS2p2WyxOLp9QYE8J6ht/8KE3FdEBNYTQ+4oHf925N7awaau
qkmAg8sijGPDopeFnP6KXmYs1OPRrb8VJ6zssm1aEux+vEpEos54TYptkd65bppr
V007y+XWXDod
-----END CERTIFICATE-----
";
const CERT_SHA256: &str = "4cf02172d01047638f7053b1364863cfbaae60764e1fee7c8b16493626c0f15a";
const OTHER_SHA256: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9";
const DEBUG_SHA256: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
const OWNER: &str = "CN=JBB Fake Upload, O=Jumbox Test";

fn fail(msg: &str) -> ExitCode {
    eprintln!("fake-gradle: {msg}");
    ExitCode::from(2)
}

fn mode() -> Vec<String> {
    std::fs::read_to_string("FakeGradleMode.txt")
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

fn has(mode: &[String], flag: &str) -> bool {
    mode.iter().any(|m| m == flag)
}

fn value(mode: &[String], key: &str) -> Option<String> {
    mode.iter()
        .find_map(|m| m.strip_prefix(&format!("{key}=")).map(str::to_string))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(at) = a.iter().position(|x| *x == "org.gradle.wrapper.GradleWrapperMain") {
        return gradle(&a[..at], &a[at + 1..]);
    }
    match a.as_slice() {
        ["pub", "get"] => flutter_pub_get(),
        ["build", kind @ ("appbundle" | "apk"), rest @ ..] => flutter_build(kind, rest),
        ["-jar", jar, "dump", "manifest", rest @ ..] if jar.contains("bundletool") => bundletool(jar, rest),
        ["-jar", jar, "verify", rest @ ..] if jar.contains("apksigner") => apksigner(jar, rest),
        ["dump", "badging", apk] => badging(Path::new(apk)),
        ["-printcert", "-jarfile", file] => printcert(Path::new(file)),
        ["-list", "-rfc", ..] => {
            print!("{CERT_PEM}");
            ExitCode::SUCCESS
        }
        other => fail(&format!("unsupported command: {other:?}")),
    }
}

// ---------------------------------------------------------------------------------------------------------- gradle

fn gradle(jvm: &[&str], rest: &[&str]) -> ExitCode {
    // JVM options: -Dorg.gradle.appname=..., -classpath <wrapper jar>.
    let mut classpath = None;
    let mut i = 0;
    while i < jvm.len() {
        match jvm[i] {
            "-classpath" | "-cp" => {
                classpath = jvm.get(i + 1).copied();
                i += 1;
            }
            o if o.starts_with("-D") => {}
            o => return fail(&format!("unexpected JVM option {o}")),
        }
        i += 1;
    }
    let Some(cp) = classpath else {
        return fail("no -classpath for the wrapper jar");
    };
    if !Path::new(cp).is_file() {
        return fail(&format!("wrapper jar {cp} not found relative to the working directory"));
    }
    let (mut no_daemon, mut plain, mut init, mut task) = (false, false, None, None);
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--no-daemon" => no_daemon = true,
            "--console=plain" => plain = true,
            "-I" => {
                init = rest.get(i + 1).copied();
                i += 1;
            }
            t if t.starts_with(':') && task.is_none() => task = Some(t),
            other => return fail(&format!("unexpected gradle argument {other}")),
        }
        i += 1;
    }
    if !(no_daemon && plain) {
        return fail("missing --no-daemon or --console=plain");
    }
    let (Some(init), Some(task)) = (init, task) else {
        return fail("missing -I <init script> or the task");
    };
    if init.contains('\\') || !Path::new(init).is_absolute() {
        return fail("the init script path must be absolute with forward slashes");
    }
    let Ok(script) = std::fs::read_to_string(init) else {
        return fail("the init script cannot be read");
    };
    // Real Gradle applies every script of `GRADLE_USER_HOME/init.d` as well as the one given with `-I`; a script
    // that is not idempotent then fails the build ("SigningConfig 'jbbUpload' already exists").
    let in_home = std::env::var("GRADLE_USER_HOME")
        .ok()
        .and_then(|h| std::fs::read_to_string(Path::new(&h).join("init.d/jbb-init.gradle")).ok());
    let mut loaded = vec![("-I", script.as_str())];
    if let Some(text) = &in_home {
        loaded.push(("init.d", text.as_str()));
    }
    if loaded.len() > 1 {
        if let Some((from, _)) = loaded.iter().find(|(_, t)| !t.contains("jbbInitLoaded")) {
            return fail(&format!(
                "SigningConfig 'jbbUpload' already exists (the init script of {from} is not idempotent and was loaded twice)"
            ));
        }
        println!("fake-gradle: init scripts loaded {}", loaded.len());
    }
    // No secret may be in argv or in the init script.
    for key in [
        "JBB_ANDROID_STORE_PASSWORD",
        "JBB_ANDROID_KEY_PASSWORD",
        "JBB_ANDROID_KEY_ALIAS",
    ] {
        let Ok(secret) = std::env::var(key) else {
            return fail(&format!("{key} is not set"));
        };
        if secret.is_empty() {
            return fail(&format!("{key} is empty"));
        }
        if std::env::args().any(|x| x.contains(&secret)) {
            return fail(&format!("{key} found in argv"));
        }
        if script.contains(&secret) {
            return fail(&format!("{key} found in the init script"));
        }
    }
    let Ok(keystore) = std::env::var("JBB_ANDROID_KEYSTORE") else {
        return fail("JBB_ANDROID_KEYSTORE is not set");
    };
    if script.contains(&keystore) || script.contains(&keystore.replace('\\', "/")) {
        return fail("the keystore path is in the init script");
    }
    if !Path::new(&keystore).is_file() {
        return fail("the keystore file does not exist");
    }
    let is_copy = Path::new(&keystore)
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("jbb-keystore."));
    println!("fake-gradle: keystore is a per-job copy: {is_copy}");
    if Path::new("key.properties").exists() {
        return fail("an uploaded key.properties is still present");
    }
    println!("fake-gradle: init script {init}");
    println!("fake-gradle: task {task}");
    println!(
        "fake-gradle: JAVA_HOME {}",
        std::env::var("JAVA_HOME").unwrap_or_default()
    );
    if let Ok(props) = std::fs::read_to_string("local.properties") {
        println!("fake-gradle: local.properties {}", props.trim().replace('\n', " | "));
    }
    println!(
        "fake-gradle: argv {}",
        std::env::args().skip(1).collect::<Vec<_>>().join(" ")
    );

    let mode = mode();
    if has(&mode, "fail") {
        eprintln!("FAILURE: Build failed with an exception. (fake)");
        return ExitCode::from(1);
    }
    if has(&mode, "hang") {
        println!("fake-gradle: hanging until killed");
        let _ = std::io::stdout().flush();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    // :module:bundleRelease / :module:assembleFreeRelease
    let Some((module_path, verb_variant)) = task[1..].rsplit_once(':') else {
        return fail("the task must look like :module:bundleRelease");
    };
    let (kind, variant) = if let Some(v) = verb_variant.strip_prefix("bundle") {
        ("aab", v)
    } else if let Some(v) = verb_variant.strip_prefix("assemble") {
        ("apk", v)
    } else {
        return fail("the task is neither bundle* nor assemble*");
    };
    if variant.is_empty() {
        return fail("the task names no variant");
    }
    let module_dir = PathBuf::from(module_path.replace(':', "/"));
    emit(
        &mode,
        kind,
        variant,
        &module_dir.join("build/outputs"),
        &module_dir.display().to_string(),
    )
}

/// Writes the artifacts of `variant` (as in the task name, `FreeRelease`) below `outputs`.
fn emit(mode: &[String], kind: &str, variant: &str, outputs: &Path, module_name: &str) -> ExitCode {
    let build = outputs.to_path_buf();
    let variant_dir = {
        let mut c = variant.chars();
        c.next()
            .map(|f| f.to_lowercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
    };
    let code: u64 = std::env::var("JBB_VERSION_CODE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let name = std::env::var("JBB_VERSION_NAME").unwrap_or_else(|_| "0".into());
    let package = value(mode, "package").unwrap_or_else(|| {
        if has(mode, "wrongpackage") {
            "com.other.app".into()
        } else {
            "com.example.fx".into()
        }
    });
    let manifest = serde_json::json!({
        "package": package,
        "versionCode": if has(mode, "wrongcode") { code + 1000 } else { code },
        "versionName": if has(mode, "wrongname") { "9.9.9".to_string() } else { name },
    });
    let signature = if has(mode, "unsigned") {
        None
    } else if has(mode, "debugsigned") {
        Some(serde_json::json!({"sha256": DEBUG_SHA256, "owner": "C=US, O=Android, CN=Android Debug"}))
    } else if has(mode, "wrongsigner") {
        Some(serde_json::json!({"sha256": OTHER_SHA256, "owner": "CN=Somebody Else"}))
    } else {
        Some(serde_json::json!({"sha256": value(mode, "signer").unwrap_or_else(|| CERT_SHA256.into()), "owner": OWNER}))
    };

    let written = if kind == "aab" {
        let dir = build.join("bundle").join(&variant_dir);
        write_artifact(
            &dir.join(format!("{module_name}-{variant_dir}.aab")),
            &manifest,
            signature.as_ref(),
        )
    } else {
        let dir = build.join("apk").join(&variant_dir);
        let first = write_artifact(
            &dir.join(format!("app-{variant_dir}.apk")),
            &manifest,
            signature.as_ref(),
        );
        if has(mode, "twoapk") {
            first.and_then(|()| {
                write_artifact(
                    &dir.join(format!("app-{variant_dir}-x86.apk")),
                    &manifest,
                    signature.as_ref(),
                )
            })
        } else {
            first
        }
    };
    if let Err(e) = written {
        return fail(&format!("cannot write the artifact: {e}"));
    }
    if !has(mode, "nomapping") {
        let dir = build.join("mapping").join(&variant_dir);
        if std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(dir.join("mapping.txt"), "a.b.C -> a:\n"))
            .is_err()
        {
            return fail("cannot write mapping.txt");
        }
    }
    println!("BUILD SUCCESSFUL in 1s");
    ExitCode::SUCCESS
}

fn write_artifact(
    path: &Path,
    manifest: &serde_json::Value,
    signature: Option<&serde_json::Value>,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::File::create(path)?;
    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default();
    let mut put = |name: &str, data: &[u8]| -> std::io::Result<()> {
        zip.start_file(name, opts).map_err(std::io::Error::other)?;
        zip.write_all(data)
    };
    put("FAKE-MANIFEST.json", manifest.to_string().as_bytes())?;
    if let Some(s) = signature {
        put("FAKE-SIGNATURE.json", s.to_string().as_bytes())?;
    }
    put("classes.dex", b"dex\n035\0")?;
    zip.finish().map_err(std::io::Error::other)?;
    Ok(())
}

// ------------------------------------------------------------------------------------------------ verification tools

fn read_entry(path: &Path, name: &str) -> Option<serde_json::Value> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut entry = zip.by_name(name).ok()?;
    let mut text = String::new();
    entry.read_to_string(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

fn manifest_of(path: &Path) -> Option<(String, u64, String)> {
    let m = read_entry(path, "FAKE-MANIFEST.json")?;
    Some((
        m["package"].as_str()?.to_string(),
        m["versionCode"].as_u64()?,
        m["versionName"].as_str()?.to_string(),
    ))
}

fn require_jar(jar: &str) -> Option<ExitCode> {
    if Path::new(jar).is_file() {
        None
    } else {
        Some(fail(&format!("jar {jar} not found")))
    }
}

fn bundletool(jar: &str, rest: &[&str]) -> ExitCode {
    if let Some(code) = require_jar(jar) {
        return code;
    }
    let [flag] = rest else {
        return fail("expected exactly --bundle=<aab>");
    };
    let Some(path) = flag.strip_prefix("--bundle=") else {
        return fail("expected --bundle=<aab>");
    };
    let Some((package, code, name)) = manifest_of(Path::new(path)) else {
        eprintln!("Error: not a valid app bundle (fake)");
        return ExitCode::from(1);
    };
    // The real tool prints the base module manifest as XML.
    println!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\"\n    android:versionCode=\"{code}\"\n    android:versionName=\"{name}\"\n    package=\"{package}\">\n  <uses-sdk android:minSdkVersion=\"24\" />\n  <application android:label=\"fake\" />\n</manifest>"
    );
    ExitCode::SUCCESS
}

fn badging(apk: &Path) -> ExitCode {
    let Some((package, code, name)) = manifest_of(apk) else {
        eprintln!("error: failed to load APK (fake)");
        return ExitCode::from(1);
    };
    println!(
        "package: name='{package}' versionCode='{code}' versionName='{name}' platformBuildVersionName='14' compileSdkVersion='34'"
    );
    println!("sdkVersion:'24'");
    ExitCode::SUCCESS
}

fn apksigner(jar: &str, rest: &[&str]) -> ExitCode {
    if let Some(code) = require_jar(jar) {
        return code;
    }
    let [flag, apk] = rest else {
        return fail("expected verify --print-certs <apk>");
    };
    if *flag != "--print-certs" {
        return fail("expected --print-certs");
    }
    match read_entry(Path::new(apk), "FAKE-SIGNATURE.json") {
        None => {
            eprintln!("DOES NOT VERIFY\nERROR: Missing META-INF/MANIFEST.MF");
            ExitCode::from(1)
        }
        Some(sig) => {
            println!("Verifies");
            println!("Signer #1 certificate DN: {}", sig["owner"].as_str().unwrap_or(""));
            println!(
                "Signer #1 certificate SHA-256 digest: {}",
                sig["sha256"].as_str().unwrap_or("")
            );
            println!("Signer #1 certificate SHA-1 digest: 0000000000000000000000000000000000000000");
            ExitCode::SUCCESS
        }
    }
}

fn printcert(file: &Path) -> ExitCode {
    match read_entry(file, "FAKE-SIGNATURE.json") {
        None => {
            println!("Not a signed jar file");
            ExitCode::SUCCESS
        }
        Some(sig) => {
            let sha = sig["sha256"].as_str().unwrap_or("");
            let colon: Vec<String> = sha
                .as_bytes()
                .chunks(2)
                .map(|c| String::from_utf8_lossy(c).to_uppercase())
                .collect();
            println!("Signer #1:\n\nSignature:\n");
            println!("Owner: {}", sig["owner"].as_str().unwrap_or(""));
            println!("Issuer: {}", sig["owner"].as_str().unwrap_or(""));
            println!("Serial number: 5b23379");
            println!("Certificate fingerprints:");
            println!("\t SHA1: 00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00");
            println!("\t SHA256: {}", colon.join(":"));
            println!("Signature algorithm name: SHA256withRSA");
            ExitCode::SUCCESS
        }
    }
}

// ----------------------------------------------------------------------------------------------------------- flutter

fn flutter_pub_get() -> ExitCode {
    if !Path::new("pubspec.yaml").is_file() {
        return fail("pub get outside a Flutter project");
    }
    println!("Resolving dependencies... (fake)");
    ExitCode::SUCCESS
}

/// `flutter build appbundle|apk --release|--debug|--profile --build-name V --build-number N [--flavor F]`, which in
/// the real tool starts the project's Gradle: the init script must be in the Gradle home's `init.d`, the signing
/// reaches it through the environment only, and the outputs land in `build/app/outputs`.
fn flutter_build(kind: &str, rest: &[&str]) -> ExitCode {
    let (mut mode_flag, mut name, mut number, mut flavor) = (None, None, None, None);
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            m @ ("--release" | "--debug" | "--profile") => mode_flag = Some(m),
            "--build-name" => {
                name = rest.get(i + 1).copied();
                i += 1;
            }
            "--build-number" => {
                number = rest.get(i + 1).copied();
                i += 1;
            }
            "--flavor" => {
                flavor = rest.get(i + 1).copied();
                i += 1;
            }
            other => return fail(&format!("unexpected flutter argument {other}")),
        }
        i += 1;
    }
    let (Some(mode_flag), Some(name), Some(number)) = (mode_flag, name, number) else {
        return fail("missing the build mode, --build-name or --build-number");
    };
    if name != std::env::var("JBB_VERSION_NAME").unwrap_or_default()
        || number != std::env::var("JBB_VERSION_CODE").unwrap_or_default()
    {
        return fail("--build-name/--build-number differ from the job's version in the environment");
    }
    if !Path::new("pubspec.yaml").is_file() || !Path::new("android").is_dir() {
        return fail("not in a Flutter project with an android/ directory");
    }
    if Path::new("android/key.properties").exists() {
        return fail("an uploaded key.properties is still present");
    }
    let Ok(home) = std::env::var("GRADLE_USER_HOME") else {
        return fail("GRADLE_USER_HOME is not set");
    };
    let init = Path::new(&home).join("init.d/jbb-init.gradle");
    let Ok(script) = std::fs::read_to_string(&init) else {
        return fail("the init script is not installed in GRADLE_USER_HOME/init.d");
    };
    for key in [
        "JBB_ANDROID_STORE_PASSWORD",
        "JBB_ANDROID_KEY_PASSWORD",
        "JBB_ANDROID_KEY_ALIAS",
        "JBB_ANDROID_KEYSTORE",
    ] {
        let Ok(secret) = std::env::var(key) else {
            return fail(&format!("{key} is not set"));
        };
        if secret.is_empty() || std::env::args().any(|x| x.contains(&secret)) || script.contains(&secret) {
            return fail(&format!("{key} is empty, in argv or in the init script"));
        }
    }
    if has(&mode(), "fail") {
        eprintln!("FAILURE: Build failed with an exception. (fake flutter)");
        return ExitCode::from(1);
    }
    let build_type = mode_flag.trim_start_matches("--");
    let cap = |s: &str| {
        let mut c = s.chars();
        c.next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
    };
    let variant = match flavor {
        Some(f) => format!("{f}{}", cap(build_type)),
        None => cap(build_type),
    };
    println!("fake-flutter: build {kind} {variant}");
    emit(
        &mode(),
        if kind == "appbundle" { "aab" } else { "apk" },
        &variant,
        Path::new("build/app/outputs"),
        "app",
    )
}
