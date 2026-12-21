//! Test double for `Unity -batchmode ... -executeMethod JumboxBuildBridge.Exporter.Export`.
//!
//! It checks the argument vector strictly (so a drifting client fails the tests) and
//! writes a structurally Unity-like iOS export (`Unity-iPhone.xcodeproj`, `Data`,
//! `Libraries`, `Info.plist` with *literal* versions) plus the exporter's JSON
//! result. It is NOT Unity: it proves the client/worker plumbing only.
//!
//! With `-buildTarget Android` and `-executeMethod JumboxBuildBridge.Exporter.ExportAndroid` it plays the Android
//! build: it needs the exporter in the project (the worker writes it), refuses any secret in argv (it knows the
//! secrets from the environment it was given), and writes `app.aab|apk`, `mapping.txt` and `symbols.zip` into
//! `-jbbOutput` in the format `jbb-fake-gradle`'s verifiers read, plus the exporter's JSON result. It also keeps a
//! counter in `Library/fake-imports` (so tests can see the Library cache being reused) and, in mode `leak`,
//! writes the password into the generated Gradle project the way the real Editor does.
//!
//! The iOS path also plays the worker's `export-ios` run. Extra switches (whitespace separated tokens in
//! `FakeMode.txt`): `trace` (counts imports in `Library/fake-imports`, records the names of its environment variables
//! in `Library/fake-env`, leaves `Temp` and `Logs` behind like the real Editor), `strictenv` (fails when the
//! environment carries any signing or Android toolchain variable: an export has none), `wrongproject` (reports another
//! project name), `wrongbuild` (reports another build number than it was given), `noproject` (reports the project but
//! does not write it).
//!
//! The bundle id comes from `ProjectSettings/FakeBundleId.txt`. Behaviour switch (a file, so parallel tests cannot interfere): `ProjectSettings/FakeMode.txt` holding `fail`, `crash`, `hang` or `nobundle`; Android also `wrongcode` (artifact with another versionCode), `resultcode` (the result claims another versionCode), `unsigned`, `nomapping`, `nosymbols`, `evilname`, `leak`, `ignoreversion`.

use std::collections::HashMap;
use std::path::Path;
use std::process::ExitCode;

fn fail(msg: &str) -> ExitCode {
    eprintln!("fake-unity: {msg}");
    ExitCode::from(2)
}

fn json_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut flags: HashMap<&str, &str> = HashMap::new();
    let mut switches = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-batchmode" | "-nographics" | "-quit" => switches.push(a),
            "-projectPath" | "-buildTarget" | "-logFile" | "-executeMethod" | "-jbbOutput" | "-jbbVersion"
            | "-jbbBuild" | "-jbbResult" | "-jbbKind" | "-jbbBuildType" => {
                let Some(v) = args.get(i + 1) else {
                    return fail(&format!("{a} needs a value"));
                };
                flags.insert(a, v.as_str());
                i += 1;
            }
            other => return fail(&format!("unexpected argument {other}")),
        }
        i += 1;
    }
    for s in ["-batchmode", "-nographics", "-quit"] {
        if !switches.contains(&s) {
            return fail(&format!("missing {s}"));
        }
    }
    let get = |k: &str| flags.get(k).copied();
    let (Some(project), Some(output), Some(version), Some(build), Some(result)) = (
        get("-projectPath"),
        get("-jbbOutput"),
        get("-jbbVersion"),
        get("-jbbBuild"),
        get("-jbbResult"),
    ) else {
        return fail("missing -projectPath/-jbbOutput/-jbbVersion/-jbbBuild/-jbbResult");
    };
    if get("-buildTarget") == Some("Android") {
        return android(
            &args,
            project,
            output,
            version,
            build,
            result,
            get("-jbbKind"),
            get("-logFile"),
        );
    }
    if get("-buildTarget") != Some("iOS") || get("-executeMethod") != Some("JumboxBuildBridge.Exporter.Export") {
        return fail("wrong -buildTarget or -executeMethod");
    }
    if build.parse::<u64>().is_err() {
        return fail("-jbbBuild must be an integer");
    }
    let project = Path::new(project);
    if !project.join("Assets/Editor/JumboxBuildBridge/JbbExporter.cs").is_file() {
        return fail("exporter script is not installed in the project");
    }
    if let Some(log) = get("-logFile") {
        let _ = std::fs::write(log, "fake unity log\nImporting assets...\n");
    }
    let write_result = |body: String| {
        let _ = std::fs::write(result, body);
    };

    let mode = std::fs::read_to_string(project.join("ProjectSettings/FakeMode.txt"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let has = |m: &str| mode.split_whitespace().any(|x| x == m);
    if has("strictenv") {
        let bad = |k: &str| {
            let u = k.to_ascii_uppercase();
            u.starts_with("JBB_")
                || u.starts_with("ANDROID_")
                || u.starts_with("GRADLE_")
                || u == "JAVA_HOME"
                || u.contains("PASSWORD")
                || u.contains("KEYSTORE")
        };
        if let Some((k, _)) = std::env::vars().find(|(k, _)| bad(k)) {
            return fail(&format!("the environment carries {k}, which an export must not see"));
        }
    }
    // A lock file from the machine the snapshot came from makes the real Editor refuse the project.
    if project.join("Temp/UnityLockfile").exists() {
        return fail("another Unity instance has the project open (Temp/UnityLockfile)");
    }
    if has("trace") {
        let lib = project.join("Library");
        let _ = std::fs::create_dir_all(&lib);
        let n: u64 = std::fs::read_to_string(lib.join("fake-imports"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let _ = std::fs::write(lib.join("fake-imports"), (n + 1).to_string());
        let mut names: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        names.sort();
        let _ = std::fs::write(lib.join("fake-env"), names.join("\n"));
        let _ = std::fs::create_dir_all(project.join("Temp"));
        let _ = std::fs::write(project.join("Temp/UnityLockfile"), "stale");
        let _ = std::fs::create_dir_all(project.join("Logs"));
        let _ = std::fs::write(project.join("Logs/Editor.log"), "log");
    }
    if has("crash") {
        return ExitCode::from(134);
    }
    if has("hang") {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    if has("fail") {
        write_result(r#"{"ok":false,"unityVersion":"fake","error":"no enabled scenes in the Build Settings"}"#.into());
        return ExitCode::from(1);
    }

    let bundle = std::fs::read_to_string(project.join("ProjectSettings/FakeBundleId.txt"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "com.example.unity".into());
    let out = Path::new(output);
    let io = |e: std::io::Error| e.to_string();
    let run = || -> Result<(), String> {
        std::fs::create_dir_all(out.join("Unity-iPhone.xcodeproj")).map_err(io)?;
        std::fs::write(
            out.join("Unity-iPhone.xcodeproj/project.pbxproj"),
            format!("// fake unity export\n\t\tPRODUCT_BUNDLE_IDENTIFIER = {bundle};\n"),
        )
        .map_err(io)?;
        std::fs::create_dir_all(out.join("Data")).map_err(io)?;
        std::fs::write(out.join("Data/level0"), b"scene").map_err(io)?;
        std::fs::create_dir_all(out.join("Libraries")).map_err(io)?;
        std::fs::write(out.join("Libraries/libil2cpp.a"), b"lib").map_err(io)?;
        let mut d = plist::Dictionary::new();
        d.insert("CFBundleIdentifier".into(), bundle.clone().into());
        d.insert("CFBundleShortVersionString".into(), version.into());
        d.insert("CFBundleVersion".into(), build.into());
        plist::Value::Dictionary(d)
            .to_file_xml(out.join("Info.plist"))
            .map_err(|e| e.to_string())
    };
    if let Err(e) = run() {
        write_result(format!("{{\"ok\":false,\"error\":{}}}", json_str(&e)));
        return ExitCode::from(1);
    }
    if has("noproject") {
        let _ = std::fs::remove_dir_all(out.join("Unity-iPhone.xcodeproj"));
    }
    let reported = if has("nobundle") {
        String::new()
    } else {
        format!(",\"bundleId\":{}", json_str(&bundle))
    };
    let reported_build = if has("wrongbuild") { "77" } else { build };
    let reported_project = if has("wrongproject") {
        "Other.xcodeproj"
    } else {
        "Unity-iPhone.xcodeproj"
    };
    write_result(format!(
        "{{\"ok\":true,\"unityVersion\":\"fake\"{reported},\"version\":{},\"build\":{},\"xcodeProject\":{}}}",
        json_str(version),
        json_str(reported_build),
        json_str(reported_project)
    ));
    ExitCode::SUCCESS
}

const CERT_SHA256: &str = "4cf02172d01047638f7053b1364863cfbaae60764e1fee7c8b16493626c0f15a";
const OWNER: &str = "CN=JBB Fake Upload, O=Jumbox Test";

fn zip_file(path: &Path, entries: &[(&str, Vec<u8>)]) -> std::io::Result<()> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path)?);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, data) in entries {
        zip.start_file(*name, opts).map_err(std::io::Error::other)?;
        zip.write_all(data)?;
    }
    zip.finish().map_err(std::io::Error::other)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn android(
    args: &[String],
    project: &str,
    output: &str,
    version: &str,
    build: &str,
    result: &str,
    kind: Option<&str>,
    log: Option<&str>,
) -> ExitCode {
    let project = Path::new(project);
    let flag = |k: &str| {
        args.iter()
            .position(|a| a == k)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    if flag("-executeMethod") != Some("JumboxBuildBridge.Exporter.ExportAndroid") {
        return fail("wrong -executeMethod for Android");
    }
    let Some(kind) = kind.filter(|k| matches!(*k, "aab" | "apk")) else {
        return fail("-jbbKind must be aab or apk");
    };
    // Unity logs its command line: no secret may be in it. The secrets are in the environment.
    let secrets: Vec<String> = ["JBB_ANDROID_STORE_PASSWORD", "JBB_ANDROID_KEY_PASSWORD"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .collect();
    for s in &secrets {
        if args.iter().any(|a| a.contains(s.as_str())) {
            return fail("a secret is in the command line");
        }
    }
    if args
        .iter()
        .any(|a| a.to_lowercase().contains("password") || a.to_lowercase().contains("keystore"))
    {
        return fail("the command line mentions signing");
    }
    let env_ok = [
        "JBB_ANDROID_KEYSTORE",
        "JBB_ANDROID_STORE_PASSWORD",
        "JBB_ANDROID_KEY_ALIAS",
        "JBB_ANDROID_KEY_PASSWORD",
    ]
    .iter()
    .all(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    if !env_ok {
        return fail("the signing environment is incomplete");
    }
    // The Editor's tools: given to the exporter, and the same ones in the variables the Editor's own tools read.
    let tool = |k: &str| std::env::var(k).unwrap_or_default();
    let (sdk, jdk, ndk) = (
        tool("JBB_UNITY_ANDROID_SDK"),
        tool("JBB_UNITY_ANDROID_JDK"),
        tool("JBB_UNITY_ANDROID_NDK"),
    );
    if sdk.is_empty() || jdk.is_empty() || ndk.is_empty() {
        return fail("the Editor's SDK, JDK and NDK are not all given");
    }
    if tool("JAVA_HOME") != jdk || tool("ANDROID_HOME") != sdk || tool("ANDROID_SDK_ROOT") != sdk {
        return fail("JAVA_HOME/ANDROID_HOME are not the Editor's JDK/SDK");
    }
    if !tool("PATH").starts_with(&format!("{jdk}/bin")) && !tool("PATH").starts_with(&format!("{jdk}\\bin")) {
        return fail("the Editor's JDK is not first on PATH");
    }
    if !Path::new(&std::env::var("JBB_ANDROID_KEYSTORE").unwrap_or_default()).is_absolute() {
        return fail("JBB_ANDROID_KEYSTORE is not an absolute path");
    }
    if !project.join("Assets/Editor/JumboxBuildBridge/JbbExporter.cs").is_file() {
        return fail("exporter script is not installed in the project");
    }
    if let Some(log) = log {
        let _ = std::fs::write(log, "fake unity log\nImporting assets...\nBuild succeeded\n");
    }
    let mode = std::fs::read_to_string(project.join("ProjectSettings/FakeMode.txt")).unwrap_or_default();
    let has = |m: &str| mode.split_whitespace().any(|x| x == m);
    let write_result = |body: String| {
        let _ = std::fs::write(result, body);
    };
    // The Library counter: how many builds imported into this Library.
    let lib = project.join("Library");
    let _ = std::fs::create_dir_all(&lib);
    let n: u64 = std::fs::read_to_string(lib.join("fake-imports"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let _ = std::fs::write(lib.join("fake-imports"), (n + 1).to_string());
    let _ = std::fs::write(lib.join("fake-tools"), format!("{sdk}\n{jdk}\n{ndk}\n"));
    if has("leak") {
        let gradle = lib.join("Bee/Android/Prj/IL2CPP/Gradle/launcher");
        let _ = std::fs::create_dir_all(&gradle);
        let _ = std::fs::write(
            gradle.join("build.gradle"),
            format!(
                "storePassword '{}'\n",
                std::env::var("JBB_ANDROID_STORE_PASSWORD").unwrap_or_default()
            ),
        );
        // The real Unity 6000.5 also records the player settings in its build graph and report.
        let bee = lib.join("Bee");
        let _ = std::fs::create_dir_all(bee.join("artifacts/Android/Gradle/launcher"));
        let _ = std::fs::write(
            bee.join("Playerfb2a7493.dag"),
            format!(
                "storePass={}",
                std::env::var("JBB_ANDROID_STORE_PASSWORD").unwrap_or_default()
            ),
        );
        let _ = std::fs::write(
            bee.join("artifacts/Android/Gradle/launcher/build.gradle"),
            format!(
                "keyPassword '{}'",
                std::env::var("JBB_ANDROID_KEY_PASSWORD").unwrap_or_default()
            ),
        );
        let _ = std::fs::write(
            lib.join("LastBuild.buildreport"),
            std::env::var("JBB_ANDROID_KEY_PASSWORD").unwrap_or_default(),
        );
        let _ = std::fs::create_dir_all(project.join("Temp"));
        let _ = std::fs::write(
            project.join("Temp/gradle.log"),
            std::env::var("JBB_ANDROID_KEY_PASSWORD").unwrap_or_default(),
        );
    }
    if has("crash") {
        return ExitCode::from(134);
    }
    if has("hang") {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    if has("fail") {
        write_result(
            r#"{"ok":false,"unityVersion":"fake","error":"BuildPlayer finished with Failed (2 errors)"}"#.into(),
        );
        return ExitCode::from(1);
    }
    let bundle = std::fs::read_to_string(project.join("ProjectSettings/FakeBundleId.txt"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "com.example.unity".into());
    let code: u64 = build.parse().unwrap_or(0);
    let artifact_code = if has("wrongcode") { code + 1000 } else { code };
    let out = Path::new(output);
    let artifact = format!("app.{kind}");
    let manifest = serde_json::json!({"package": bundle, "versionCode": artifact_code, "versionName": version});
    let mut entries: Vec<(&str, Vec<u8>)> = vec![
        ("FAKE-MANIFEST.json", manifest.to_string().into_bytes()),
        ("classes.dex", b"dex\n035\0".to_vec()),
    ];
    if !has("unsigned") {
        entries.push((
            "FAKE-SIGNATURE.json",
            serde_json::json!({"sha256": CERT_SHA256, "owner": OWNER})
                .to_string()
                .into_bytes(),
        ));
    }
    let run = || -> std::io::Result<()> {
        std::fs::create_dir_all(out)?;
        zip_file(&out.join(&artifact), &entries)?;
        if !has("nomapping") {
            std::fs::write(out.join("mapping.txt"), "a.b.C -> a:\n")?;
        }
        if kind == "aab" && !has("nosymbols") {
            zip_file(
                &out.join("symbols.zip"),
                &[("lib/arm64-v8a/libil2cpp.so.sym", b"sym".to_vec())],
            )?;
        }
        Ok(())
    };
    if let Err(e) = run() {
        write_result(format!("{{\"ok\":false,\"error\":{}}}", json_str(&e.to_string())));
        return ExitCode::from(1);
    }
    let reported_code = if has("resultcode") { code + 1 } else { code };
    let reported_version = if has("ignoreversion") { "0.0.0" } else { version };
    let artifact_field = if has("evilname") {
        "../app.aab".to_string()
    } else {
        artifact
    };
    write_result(format!(
        "{{\"ok\":true,\"unityVersion\":\"fake\",\"bundleId\":{},\"version\":{},\"versionCode\":{reported_code},\"artifact\":{},\"mapping\":{},\"symbols\":{}}}",
        json_str(&bundle),
        json_str(reported_version),
        json_str(&artifact_field),
        if has("nomapping") {
            "null".to_string()
        } else {
            json_str("mapping.txt")
        },
        if kind == "aab" && !has("nosymbols") {
            json_str("symbols.zip")
        } else {
            "null".to_string()
        },
    ));
    ExitCode::SUCCESS
}
