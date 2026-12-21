// Jumbox Build Bridge: batch-mode exporter. Installed with `jbb unity install` (iOS, on the
// user's PC) or written by the worker into its own copy of the project (Android build, iOS export
// job). It is only ever invoked by Jumbox Build Bridge:
//
//   iOS:     Unity -batchmode -nographics -quit -projectPath <p> -buildTarget iOS
//                  -executeMethod JumboxBuildBridge.Exporter.Export
//                  -jbbOutput <dir> -jbbVersion <v> -jbbBuild <n> -jbbResult <file.json>
//   Android: Unity -batchmode -nographics -quit -projectPath <p> -buildTarget Android
//                  -executeMethod JumboxBuildBridge.Exporter.ExportAndroid
//                  -jbbOutput <dir> -jbbVersion <v> -jbbBuild <code> -jbbKind aab|apk
//                  -jbbBuildType release|debug -jbbResult <file.json>
//
// iOS: exports the Xcode project into <dir>. Android: builds the AAB/APK and copies it, its
// mapping and its symbols zip into <dir>. Both write a small JSON result and exit non-zero on any
// failure. Version/build are set for the run only and restored afterwards.
//
// SECRETS: Unity logs its command line, so the Android keystore settings are NEVER arguments.
// They are read from the environment of the Editor process (JBB_ANDROID_KEYSTORE,
// JBB_ANDROID_STORE_PASSWORD, JBB_ANDROID_KEY_ALIAS, JBB_ANDROID_KEY_PASSWORD), applied to
// PlayerSettings for the build only, and cleared again before the Editor exits. Nothing here
// ever logs or reports them.
using System;
using System.IO;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Text;
using UnityEditor;
using UnityEngine;
using UnityEditor.Build.Reporting;
#if UNITY_2021_2_OR_NEWER
using UnityEditor.Build;
#endif

namespace JumboxBuildBridge
{
    public static class Exporter
    {
        public static void Export()
        {
            string result = Arg("-jbbResult");
            string oldVersion = PlayerSettings.bundleVersion;
            string oldBuild = PlayerSettings.iOS.buildNumber;
            try
            {
                string output = Required("-jbbOutput");
                string version = Required("-jbbVersion");
                string build = Required("-jbbBuild");
                if (result == null) throw new ArgumentException("missing -jbbResult");

                var scenes = EditorBuildSettings.scenes.Where(s => s.enabled).Select(s => s.path).ToArray();
                if (scenes.Length == 0)
                    throw new InvalidOperationException("no enabled scenes in the Build Settings");

                PlayerSettings.bundleVersion = version;
                PlayerSettings.iOS.buildNumber = build;

                var options = new BuildPlayerOptions
                {
                    scenes = scenes,
                    locationPathName = output,
                    target = BuildTarget.iOS,
                    options = BuildOptions.None,
                };
                BuildReport report = BuildPipeline.BuildPlayer(options);
                if (report.summary.result != BuildResult.Succeeded)
                    throw new InvalidOperationException(
                        "BuildPlayer finished with " + report.summary.result + " (" + report.summary.totalErrors + " errors)");

                string project = Directory.GetDirectories(output, "*.xcodeproj").Select(Path.GetFileName).FirstOrDefault();
                if (project == null) throw new InvalidOperationException("no .xcodeproj was generated");

                WriteResult(result, true, null, version, build, project);
                RestoreAndExit(oldVersion, oldBuild, 0);
            }
            catch (Exception e)
            {
                // The innermost message, like the Android build: reflection wraps the useful one.
                string why = Describe(e);
                WriteResult(result, false, why, null, null, null);
                Debug.LogError("[jbb] export failed: " + why);
                RestoreAndExit(oldVersion, oldBuild, 1);
            }
        }


        // ---------------------------------------------------------------- Android

        public static void ExportAndroid()
        {
            string result = Arg("-jbbResult");
            string oldVersion = PlayerSettings.bundleVersion;
            int oldCode = PlayerSettings.Android.bundleVersionCode;
            bool oldBundle = EditorUserBuildSettings.buildAppBundle;
            bool oldCustom = PlayerSettings.Android.useCustomKeystore;
            string oldKeystore = PlayerSettings.Android.keystoreName;
            string oldAlias = PlayerSettings.Android.keyaliasName;
            try
            {
                string output = Required("-jbbOutput");
                string version = Required("-jbbVersion");
                string code = Required("-jbbBuild");
                string kind = Required("-jbbKind");
                string buildType = Arg("-jbbBuildType") ?? "release";
                if (result == null) throw new ArgumentException("missing -jbbResult");
                if (kind != "aab" && kind != "apk") throw new ArgumentException("-jbbKind must be aab or apk");
                int versionCode;
                if (!int.TryParse(code, out versionCode) || versionCode < 1)
                    throw new ArgumentException("-jbbBuild must be a positive integer");

                var scenes = EditorBuildSettings.scenes.Where(s => s.enabled).Select(s => s.path).ToArray();
                if (scenes.Length == 0)
                    throw new InvalidOperationException("no enabled scenes in the Build Settings");

                ConfigureExternalTools();
                PlayerSettings.bundleVersion = version;
                PlayerSettings.Android.bundleVersionCode = versionCode;
                EditorUserBuildSettings.buildAppBundle = kind == "aab";
                EditorUserBuildSettings.androidBuildSystem = AndroidBuildSystem.Gradle;
#if UNITY_2021_2_OR_NEWER
                if (kind == "aab") EditorUserBuildSettings.androidCreateSymbols = AndroidCreateSymbols.Public;
#endif
                ApplySigning();

                // The build goes to its own directory so that the files next to it (the symbols zip) are
                // exactly this build's.
                string work = Path.Combine(output, "jbb-unity-build");
                if (Directory.Exists(work)) Directory.Delete(work, true);
                Directory.CreateDirectory(work);
                string built = Path.Combine(work, "app." + kind);

                var options = new BuildPlayerOptions
                {
                    scenes = scenes,
                    locationPathName = built,
                    target = BuildTarget.Android,
                    options = buildType == "debug" ? BuildOptions.Development : BuildOptions.None,
                };
                BuildReport report = BuildPipeline.BuildPlayer(options);
                if (report.summary.result != BuildResult.Succeeded)
                    throw new InvalidOperationException(
                        "BuildPlayer finished with " + report.summary.result + " (" + report.summary.totalErrors + " errors)");
                if (!File.Exists(built)) throw new InvalidOperationException("no ." + kind + " was generated");

                string artifactName = "app." + kind;
                File.Copy(built, Path.Combine(output, artifactName), true);
                string mappingName = null;
                string mapping = FindMapping(buildType);
                if (mapping != null)
                {
                    mappingName = "mapping.txt";
                    File.Copy(mapping, Path.Combine(output, mappingName), true);
                }
                string symbolsName = null;
                foreach (string z in Directory.GetFiles(work, "*.symbols.zip"))
                {
                    symbolsName = "symbols.zip";
                    File.Copy(z, Path.Combine(output, symbolsName), true);
                    break;
                }
                Directory.Delete(work, true);

                WriteAndroidResult(result, true, null, version, versionCode, artifactName, mappingName, symbolsName);
                RestoreAndroidAndExit(oldVersion, oldCode, oldBundle, oldCustom, oldKeystore, oldAlias, 0);
            }
            catch (Exception e)
            {
                string why = Describe(e);
                WriteAndroidResult(result, false, why, null, 0, null, null, null);
                Debug.LogError("[jbb] android build failed: " + why);
                RestoreAndroidAndExit(oldVersion, oldCode, oldBundle, oldCustom, oldKeystore, oldAlias, 1);
            }
        }

        // The message of the innermost exception: reflection wraps the useful one.
        static string Describe(Exception e)
        {
            while (e.InnerException != null) e = e.InnerException;
            return e.GetType().Name + ": " + e.Message;
        }

        static string Env(string name)
        {
            string v = Environment.GetEnvironmentVariable(name);
            return string.IsNullOrEmpty(v) ? null : v;
        }

        // The key material comes from the environment only. If a keystore is given, the other three
        // variables are required; without a keystore the project's own settings are used (never the case on
        // the worker for a release build: the build is verified against the worker's certificate).
        static void ApplySigning()
        {
            string keystore = Env("JBB_ANDROID_KEYSTORE");
            if (keystore == null) return;
            string storePass = Env("JBB_ANDROID_STORE_PASSWORD");
            string alias = Env("JBB_ANDROID_KEY_ALIAS");
            string keyPass = Env("JBB_ANDROID_KEY_PASSWORD");
            if (storePass == null || alias == null || keyPass == null)
                throw new InvalidOperationException("the signing environment is incomplete");
            PlayerSettings.Android.useCustomKeystore = true;
            PlayerSettings.Android.keystoreName = keystore;
            PlayerSettings.Android.keystorePass = storePass;
            PlayerSettings.Android.keyaliasName = alias;
            PlayerSettings.Android.keyaliasPass = keyPass;
        }

        static void ClearSigning(bool custom, string keystore, string alias)
        {
            PlayerSettings.Android.keystorePass = "";
            PlayerSettings.Android.keyaliasPass = "";
            PlayerSettings.Android.keystoreName = keystore ?? "";
            PlayerSettings.Android.keyaliasName = alias ?? "";
            PlayerSettings.Android.useCustomKeystore = custom;
        }

        // The Editor's External Tools (SDK, JDK, NDK) from the worker's configuration. They are the Editor's
        // per-user preferences, so the previous values are put back before the Editor exits. Set through
        // reflection: the class lives in the Android module's assembly, which a project without that module lacks.
        // Unity validates what it is given (it refuses a JDK of another major version, for instance) and the value
        // is read back: a tool the Editor did not take is an error, never a silent fall back to whatever the
        // preferences held. The values are the worker's choice, so that the Editor never has to repair an SDK with
        // an elevated sdkmanager.
        static readonly List<KeyValuePair<PropertyInfo, string>> s_oldTools = new List<KeyValuePair<PropertyInfo, string>>();

        static void ConfigureExternalTools()
        {
            var settings = AppDomain.CurrentDomain.GetAssemblies()
                .Select(a => a.GetType("UnityEditor.Android.AndroidExternalToolsSettings", false))
                .FirstOrDefault(t => t != null);
            foreach (var pair in new Dictionary<string, string>
            {
                { "sdkRootPath", "JBB_UNITY_ANDROID_SDK" },
                { "jdkRootPath", "JBB_UNITY_ANDROID_JDK" },
                { "ndkRootPath", "JBB_UNITY_ANDROID_NDK" },
            })
            {
                string value = Env(pair.Value);
                if (value == null) continue;
                if (settings == null)
                    throw new InvalidOperationException("the Android Build Support module is not installed in this Editor");
                var prop = settings.GetProperty(pair.Key, BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static);
                if (prop == null || !prop.CanWrite)
                    throw new InvalidOperationException("this Editor has no settable " + pair.Key);
                s_oldTools.Add(new KeyValuePair<PropertyInfo, string>(prop, prop.GetValue(null, null) as string));
                prop.SetValue(null, value, null);
                string now = prop.GetValue(null, null) as string;
                if (!SamePath(now, value))
                    throw new InvalidOperationException("the Editor did not take " + pair.Key + " (it kept a different value)");
            }
        }

        static bool SamePath(string a, string b)
        {
            if (a == null || b == null) return false;
            Func<string, string> n = p => p.Replace('\\', '/').TrimEnd('/');
            return string.Equals(n(a), n(b), StringComparison.OrdinalIgnoreCase);
        }

        static void RestoreExternalTools()
        {
            foreach (var old in s_oldTools)
            {
                try { old.Key.SetValue(null, old.Value ?? "", null); }
                catch (Exception) { /* the old value may no longer be valid; the preference stays as the worker set it */ }
            }
            s_oldTools.Clear();
        }

        // R8/ProGuard mapping of this build, when code shrinking produced one: the newest mapping.txt below
        // the Library's Android build output for the build type.
        static string FindMapping(string buildType)
        {
            string root = Path.Combine("Library", "Bee", "Android");
            if (!Directory.Exists(root)) return null;
            string best = null;
            DateTime bestTime = DateTime.MinValue;
            foreach (string f in Directory.GetFiles(root, "mapping.txt", SearchOption.AllDirectories))
            {
                string norm = f.Replace('\\', '/');
                if (!norm.Contains("/outputs/mapping/" + buildType + "/")) continue;
                DateTime t = File.GetLastWriteTimeUtc(f);
                if (t > bestTime) { best = f; bestTime = t; }
            }
            return best;
        }

        static void RestoreAndroidAndExit(string version, int code, bool bundle, bool custom, string keystore, string alias, int exit)
        {
            ClearSigning(custom, keystore, alias);
            RestoreExternalTools();
            PlayerSettings.bundleVersion = version;
            PlayerSettings.Android.bundleVersionCode = code;
            EditorUserBuildSettings.buildAppBundle = bundle;
            EditorApplication.Exit(exit);
        }

        static void WriteAndroidResult(string path, bool ok, string error, string version, int versionCode,
            string artifact, string mapping, string symbols)
        {
            if (string.IsNullOrEmpty(path)) return;
            var sb = new StringBuilder();
            sb.Append("{\"ok\":").Append(ok ? "true" : "false");
            sb.Append(",\"unityVersion\":").Append(Q(Application.unityVersion));
            if (ok)
            {
#if UNITY_2021_2_OR_NEWER
                string id = PlayerSettings.GetApplicationIdentifier(NamedBuildTarget.Android);
#else
                string id = PlayerSettings.GetApplicationIdentifier(BuildTargetGroup.Android);
#endif
                sb.Append(",\"bundleId\":").Append(Q(id));
                sb.Append(",\"version\":").Append(Q(version));
                sb.Append(",\"versionCode\":").Append(versionCode);
                sb.Append(",\"artifact\":").Append(Q(artifact));
                sb.Append(",\"mapping\":").Append(Q(mapping));
                sb.Append(",\"symbols\":").Append(Q(symbols));
            }
            else
            {
                sb.Append(",\"error\":").Append(Q(error ?? "unknown error"));
            }
            sb.Append("}");
            File.WriteAllText(path, sb.ToString(), new UTF8Encoding(false));
        }

        // ---------------------------------------------------------------- iOS

        static void RestoreAndExit(string version, string build, int code)
        {
            PlayerSettings.bundleVersion = version;
            PlayerSettings.iOS.buildNumber = build;
            EditorApplication.Exit(code);
        }

        static string BundleId()
        {
#if UNITY_2021_2_OR_NEWER
            return PlayerSettings.GetApplicationIdentifier(NamedBuildTarget.iOS);
#else
            return PlayerSettings.GetApplicationIdentifier(BuildTargetGroup.iOS);
#endif
        }

        static void WriteResult(string path, bool ok, string error, string version, string build, string project)
        {
            if (string.IsNullOrEmpty(path)) return;
            var sb = new StringBuilder();
            sb.Append("{\"ok\":").Append(ok ? "true" : "false");
            sb.Append(",\"unityVersion\":").Append(Q(Application.unityVersion));
            if (ok)
            {
                sb.Append(",\"bundleId\":").Append(Q(BundleId()));
                sb.Append(",\"version\":").Append(Q(version));
                sb.Append(",\"build\":").Append(Q(build));
                sb.Append(",\"xcodeProject\":").Append(Q(project));
            }
            else
            {
                sb.Append(",\"error\":").Append(Q(error ?? "unknown error"));
            }
            sb.Append("}");
            File.WriteAllText(path, sb.ToString(), new UTF8Encoding(false));
        }

        static string Q(string s)
        {
            if (s == null) return "null";
            var sb = new StringBuilder("\"");
            foreach (char c in s)
            {
                switch (c)
                {
                    case '"': sb.Append("\\\""); break;
                    case '\\': sb.Append("\\\\"); break;
                    case '\n': sb.Append("\\n"); break;
                    case '\r': sb.Append("\\r"); break;
                    case '\t': sb.Append("\\t"); break;
                    default:
                        if (c < 0x20) sb.Append("\\u").Append(((int)c).ToString("x4"));
                        else sb.Append(c);
                        break;
                }
            }
            return sb.Append('"').ToString();
        }

        static string Arg(string name)
        {
            var args = Environment.GetCommandLineArgs();
            for (int i = 0; i < args.Length - 1; i++)
                if (args[i] == name) return args[i + 1];
            return null;
        }

        static string Required(string name)
        {
            string v = Arg(name);
            if (string.IsNullOrEmpty(v)) throw new ArgumentException("missing " + name);
            return v;
        }
    }
}
