//! Gradle invocation: names derived from the manifest, the init script, and the argv/environment of one run.
//!
//! Gradle is started as `java -classpath gradle/wrapper/gradle-wrapper.jar org.gradle.wrapper.GradleWrapperMain`
//! with the project as working directory: never `gradlew.bat`, so no `cmd.exe` quoting is involved and every
//! manifest-derived name is one argv element. No secret is ever an argument: the keystore path, passwords and alias
//! reach the init script through the process environment.

/// Environment variables read by [`INIT_SCRIPT`]. Only the first two and the build type are non-secret.
pub const ENV_VERSION_CODE: &str = "JBB_VERSION_CODE";
pub const ENV_VERSION_NAME: &str = "JBB_VERSION_NAME";
pub const ENV_BUILD_TYPE: &str = "JBB_ANDROID_BUILD_TYPE";
pub const ENV_KEYSTORE: &str = "JBB_ANDROID_KEYSTORE";
pub const ENV_STORE_TYPE: &str = "JBB_ANDROID_STORE_TYPE";
pub const ENV_STORE_PASSWORD: &str = "JBB_ANDROID_STORE_PASSWORD";
pub const ENV_KEY_ALIAS: &str = "JBB_ANDROID_KEY_ALIAS";
pub const ENV_KEY_PASSWORD: &str = "JBB_ANDROID_KEY_PASSWORD";

/// Where the wrapper jar lives, relative to the Gradle project.
pub const WRAPPER_JAR: &str = "gradle/wrapper/gradle-wrapper.jar";
pub const WRAPPER_MAIN: &str = "org.gradle.wrapper.GradleWrapperMain";
/// File name of the init script inside the job's `tmp` directory.
pub const INIT_SCRIPT_NAME: &str = "jbb-init.gradle";

/// The marker the script sets on the Gradle instance: whichever way the script reaches Gradle (`-I` or the Gradle
/// home's `init.d`, which Flutter needs), a second load in the same build does nothing.
pub const INIT_LOADED_FLAG: &str = "jbbInitLoaded";

/// The init script. It holds no secret and no job specific value: signing and the version come from the
/// environment, so the same text serves every job. It is idempotent (the Flutter adapter installs it in the Gradle
/// home's `init.d` while the Gradle adapters pass it with `-I`, and one worker Gradle home serves both). It signs
/// every release-type variant with the worker's keystore (overriding any signing configuration of the project) and
/// forces `versionCode` and `versionName`. Both are applied from an `afterEvaluate` registered before the Android
/// Gradle plugin is applied: it runs after the project's own build script (so the project's own `onVariants` and
/// `finalizeDsl` blocks are registered by then) and before the plugin runs its callbacks, which run in registration
/// order, so ours come last and win.
pub const INIT_SCRIPT: &str = r#"// Written by Jumbox Build Bridge for this one build. It holds no secrets: every value is read from the
// environment of the Gradle process.
def jbbExtra = gradle.extensions.extraProperties
if (!jbbExtra.has('jbbInitLoaded')) {
    jbbExtra.set('jbbInitLoaded', true)
    def jbbEnv = { String name ->
        def v = System.getenv(name)
        (v == null || v.isEmpty()) ? null : v
    }

    allprojects { p ->
        p.afterEvaluate {
            if (!p.pluginManager.hasPlugin('com.android.application')) {
                return
            }
            def components = p.extensions.findByName('androidComponents')
            if (components == null) {
                throw new GradleException('Jumbox Build Bridge needs the Android Gradle plugin 7.0 or newer')
            }
            def keystore = jbbEnv('JBB_ANDROID_KEYSTORE')
            if (keystore != null) {
                components.finalizeDsl { ext ->
                    def cfg = ext.signingConfigs.findByName('jbbUpload')
                    if (cfg == null) {
                        cfg = ext.signingConfigs.create('jbbUpload')
                    }
                    cfg.storeFile = new File(keystore)
                    cfg.storePassword = jbbEnv('JBB_ANDROID_STORE_PASSWORD')
                    cfg.keyAlias = jbbEnv('JBB_ANDROID_KEY_ALIAS')
                    cfg.keyPassword = jbbEnv('JBB_ANDROID_KEY_PASSWORD')
                    def storeType = jbbEnv('JBB_ANDROID_STORE_TYPE')
                    if (storeType != null) {
                        cfg.storeType = storeType
                    }
                    def buildType = jbbEnv('JBB_ANDROID_BUILD_TYPE') ?: 'release'
                    ext.buildTypes.configureEach { bt ->
                        if (bt.name == buildType) {
                            bt.signingConfig = cfg
                        }
                    }
                    // A flavor's own signing configuration wins over the build type's: take it over as well.
                    ext.productFlavors.configureEach { f ->
                        f.signingConfig = cfg
                    }
                }
            }
            def code = jbbEnv('JBB_VERSION_CODE')
            def name = jbbEnv('JBB_VERSION_NAME')
            components.onVariants(components.selector().all()) { variant ->
                variant.outputs.each { out ->
                    if (code != null) {
                        out.versionCode.set(Integer.parseInt(code))
                    }
                    if (name != null) {
                        out.versionName.set(name)
                    }
                }
            }
        }
    }
}
"#;

/// A Gradle name taken from the manifest: a build type or a product flavor.
pub fn valid_variant_part(s: &str) -> bool {
    let mut b = s.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphabetic())
        && s.len() <= 64
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// A Gradle project path: `app`, `:app`, `:feature:app` (segments of letters, digits, `_`, `.`, `-`).
pub fn valid_module(s: &str) -> bool {
    let path = s.strip_prefix(':').unwrap_or(s);
    !path.is_empty()
        && s.len() <= 128
        && path.split(':').all(|seg| {
            !seg.is_empty()
                && !seg.starts_with('-')
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        })
}

/// The module's directory relative to the Gradle project root (`:feature:app` gives `feature/app`).
pub fn module_dir(module: &str) -> String {
    module.trim_start_matches(':').replace(':', "/")
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

fn decapitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_lowercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// A build variant: an optional product flavor and a build type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variant {
    pub flavor: Option<String>,
    pub build_type: String,
}

impl Variant {
    pub fn new(flavor: Option<&str>, build_type: &str) -> Result<Self, String> {
        if !valid_variant_part(build_type) {
            return Err(format!(
                "the Android build type `{build_type}` must be a plain name (letters, digits and `_`)"
            ));
        }
        if let Some(f) = flavor
            && !valid_variant_part(f)
        {
            return Err(format!(
                "the Android flavor `{f}` must be a plain name (letters, digits and `_`)"
            ));
        }
        Ok(Self {
            flavor: flavor.map(str::to_string),
            build_type: build_type.to_string(),
        })
    }

    /// The part of task names after `bundle`/`assemble`: `FreeRelease`, `Release`.
    pub fn task_suffix(&self) -> String {
        format!(
            "{}{}",
            self.flavor.as_deref().map(capitalize).unwrap_or_default(),
            capitalize(&self.build_type)
        )
    }

    /// The variant's directory name under `outputs/bundle` and `outputs/mapping`: `freeRelease`, `release`.
    pub fn dir_name(&self) -> String {
        match &self.flavor {
            Some(f) => format!("{}{}", decapitalize(f), capitalize(&self.build_type)),
            None => decapitalize(&self.build_type),
        }
    }
}

/// `:app:bundleRelease`.
pub fn task_path(module: &str, bundle: bool, variant: &Variant) -> String {
    format!(
        ":{}:{}{}",
        module.trim_start_matches(':'),
        if bundle { "bundle" } else { "assemble" },
        variant.task_suffix()
    )
}

/// Arguments after `java`. `project_dir_rel_jar` is the wrapper jar relative to the working directory (the Gradle
/// project); `init_script` is an absolute path with forward slashes.
pub fn gradle_args(init_script: &str, task: &str) -> Vec<String> {
    [
        "-Dorg.gradle.appname=gradlew",
        "-classpath",
        WRAPPER_JAR,
        WRAPPER_MAIN,
        "--no-daemon",
        "--console=plain",
        "-I",
        init_script,
        task,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_names_follow_the_plugin_conventions() {
        let v = Variant::new(None, "release").unwrap();
        assert_eq!(
            (v.task_suffix().as_str(), v.dir_name().as_str()),
            ("Release", "release")
        );
        let v = Variant::new(Some("free"), "release").unwrap();
        assert_eq!(
            (v.task_suffix().as_str(), v.dir_name().as_str()),
            ("FreeRelease", "freeRelease")
        );
        let v = Variant::new(Some("paidPro"), "staging").unwrap();
        assert_eq!(v.task_suffix(), "PaidProStaging");
        assert_eq!(v.dir_name(), "paidProStaging");
        assert_eq!(task_path(":feature:app", true, &v), ":feature:app:bundlePaidProStaging");
        assert_eq!(
            task_path("app", false, &Variant::new(None, "release").unwrap()),
            ":app:assembleRelease"
        );
    }

    #[test]
    fn names_that_could_change_the_command_are_refused() {
        for bad in ["", "-x", "re lease", "rel;ease", "a/b", "1a", "x\"y", "a-b"] {
            assert!(!valid_variant_part(bad), "{bad}");
            assert!(Variant::new(None, bad).is_err(), "{bad}");
        }
        assert!(Variant::new(Some("--init-script"), "release").is_err());
        for good in ["app", ":app", ":feature:app", "composeApp", "my-app.core"] {
            assert!(valid_module(good), "{good}");
        }
        for bad in [
            "", ":", "app:", "a::b", "-app", "../x", "a b", "a;b", "a\\b", "a:..", "a/b",
        ] {
            assert!(!valid_module(bad), "{bad}");
        }
        assert_eq!(module_dir(":feature:app"), "feature/app");
        assert_eq!(module_dir("app"), "app");
    }

    #[test]
    fn argv_is_the_wrapper_main_class_and_carries_no_secret() {
        let args = gradle_args("C:/jbb/tmp/jbb-init.gradle", ":app:bundleRelease");
        assert_eq!(args[1..3], ["-classpath", WRAPPER_JAR]);
        assert!(args.contains(&"--no-daemon".to_string()) && args.contains(&"--console=plain".to_string()));
        assert_eq!(args.last().map(String::as_str), Some(":app:bundleRelease"));
        assert!(
            !args
                .iter()
                .any(|a| a.ends_with(".bat") || a.contains("password") || a.starts_with("-P"))
        );
    }

    #[test]
    fn init_script_has_no_secret_and_forces_signing_and_version() {
        // It may name the environment variables, never a value.
        for var in [
            ENV_KEYSTORE,
            ENV_STORE_PASSWORD,
            ENV_KEY_PASSWORD,
            ENV_KEY_ALIAS,
            ENV_VERSION_CODE,
            ENV_VERSION_NAME,
        ] {
            assert!(INIT_SCRIPT.contains(var), "{var}");
        }
        assert!(INIT_SCRIPT.contains("finalizeDsl") && INIT_SCRIPT.contains("onVariants"));
        // Idempotent: guarded by the marker, and an existing signing configuration is reused, not created again.
        assert!(INIT_SCRIPT.contains(&format!("has('{INIT_LOADED_FLAG}')")));
        assert!(INIT_SCRIPT.contains("findByName('jbbUpload')"));
        // Registered after the project's own build script ran, so our onVariants runs last.
        assert!(INIT_SCRIPT.contains("p.afterEvaluate") && !INIT_SCRIPT.contains("withPlugin"));
        assert!(!INIT_SCRIPT.contains('\\'), "forward slashes and no escapes only");
    }
}
