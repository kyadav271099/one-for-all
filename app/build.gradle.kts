import com.google.gms.googleservices.GoogleServicesPlugin.MissingGoogleServicesStrategy

plugins {
  alias(libs.plugins.android.application)
  alias(libs.plugins.kotlin.compose)
  alias(libs.plugins.kotlin.serialization)
  alias(libs.plugins.secrets)
  alias(libs.plugins.google.services)
}

val ffmpegThirdPartyDir = layout.projectDirectory.dir("src/main/cpp/third_party/ffmpeg")
val ffmpegJniLibsDir = layout.buildDirectory.dir("generated/jniLibs/ffmpeg")
val ffmpegTargetAbis = listOf("arm64-v8a")
val ffmpegSharedLibs = listOf("libavformat.so", "libavcodec.so", "libavutil.so", "libswresample.so")

android {
  namespace = "com.oneforall.oneforall"
  compileSdk = 37
  ndkVersion = "28.0.13004108"

  defaultConfig {
    applicationId = "com.oneforall.oneforall"
    minSdk = 26
    targetSdk = 37
    versionCode = 1
    versionName = "1.0.0"

    testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

    ndk {
      abiFilters += listOf("arm64-v8a")
    }

    externalNativeBuild {
      cmake {
        arguments += listOf(
          "-DANDROID_STL=c++_shared",
          "-DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON",
        )
        cppFlags += listOf(
          "-std=c++20",
          "-O3",
          "-fvisibility=hidden",
          "-ffunction-sections",
          "-fdata-sections",
          "-flto=thin",
        )
      }
    }
  }

  androidResources {
    // Strip unused third-party locale string tables to minimize APK/resource footprint
    localeFilters += setOf("en")
  }

  externalNativeBuild {
    cmake {
      path = file("src/main/cpp/CMakeLists.txt")
    }
  }

  // Do not remove or modify these signingConfigs. They are necessary for building, installing,
  // and updating Android apps in AI Studio.
  signingConfigs {
    create("release") {
      val keystorePath = System.getenv("KEYSTORE_PATH") ?: "${rootDir}/my-upload-key.jks"
      storeFile = file(keystorePath)
      storePassword = System.getenv("STORE_PASSWORD")
      keyAlias = "upload"
      keyPassword = System.getenv("KEY_PASSWORD")
    }
    create("debugConfig") {
      storeFile = file("${rootDir}/debug.keystore")
      storePassword = "android"
      keyAlias = "androiddebugkey"
      keyPassword = "android"
    }
  }

  buildTypes {
    release {
      isCrunchPngs = false
      isMinifyEnabled = true
      isShrinkResources = true
      proguardFiles(
        getDefaultProguardFile("proguard-android-optimize.txt"),
        "proguard-rules.pro",
      )
      // Do not remove or modify this signingConfig assignment. It is necessary for Android apps in
      // AI Studio.
      signingConfig = signingConfigs.getByName("release")
    }
    debug {
      isMinifyEnabled = false
      isShrinkResources = false
      // Do not remove or modify this signingConfig assignment. It is necessary for Android apps in
      // AI Studio.
      signingConfig = signingConfigs.getByName("debugConfig")
    }
  }

  packaging {
    jniLibs {
      // Required so PackageManager extracts libpython.zip.so, libpython.so, and libqjs.so
      // into nativeLibraryDir for youtubedl-android and SELinux execve() on targetSdk 37.
      // All arm64-v8a ELF .so binaries are compiled with 16 KB LOAD alignment (align 2**14),
      // keeping full Android 16 KB page-size compliance when extracted.
      useLegacyPackaging = true
      // Prevent duplicate merge errors when CMake IMPORTED SHARED targets also emit runtime libs.
      pickFirsts += ffmpegSharedLibs.map { "**/$it" }
      // Preserve pre-stripped unversioned FFmpeg 8.1.4 SONAMEs and 16 KB alignment as built.
      keepDebugSymbols += ffmpegSharedLibs.map { "**/$it" }
    }
    resources {
      excludes += setOf(
        "/META-INF/{AL2.0,LGPL2.1}",
        "/META-INF/LICENSE*",
        "/META-INF/NOTICE*",
        "/META-INF/DEPENDENCIES",
        "/META-INF/CHANGES",
        "/META-INF/*.kotlin_module",
        "DebugProbesKt.bin",
        "kotlin-tooling-metadata.json",
      )
    }
  }

  compileOptions {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
  }

  buildFeatures {
    compose = true
    buildConfig = true
  }

  testOptions {
    unitTests {
      isIncludeAndroidResources = true
    }
  }

  dependenciesInfo {
    includeInApk = false
    includeInBundle = true
  }
}

composeCompiler {
  // Strong skipping, intrinsic remember, and optimized non-skipping groups are enabled by default
  // in Kotlin 2.4.x; omit source information and trace markers to shrink Compose DEX bytecode.
  includeSourceInformation = false
  includeTraceMarkers = false
  stabilityConfigurationFiles.add(layout.projectDirectory.file("compose_compiler_config.conf"))
}

fun resolveCargoExecutable(): File? {
  val pathDirs = (System.getenv("PATH") ?: "")
    .split(File.pathSeparator)
    .filter { it.isNotBlank() }
    .map(::File)
  val homeCargoDir = File(System.getProperty("user.home"), ".cargo/bin")
  return (pathDirs + homeCargoDir)
    .flatMap { dir -> listOf(File(dir, "cargo"), File(dir, "cargo.exe")) }
    .firstOrNull { it.isFile && it.canExecute() }
}

val cargoExecutable = resolveCargoExecutable()
val hasCargoToolchain = cargoExecutable != null
val rustProjectDir = layout.projectDirectory.dir("src/main/rust")
val jniLibsOutputDir = layout.projectDirectory.dir("src/main/jniLibs")

abstract class SyncFfmpegJniLibsTask : org.gradle.api.DefaultTask() {
  @get:org.gradle.api.tasks.InputFiles
  @get:org.gradle.api.tasks.PathSensitive(org.gradle.api.tasks.PathSensitivity.RELATIVE)
  abstract val ffmpegLibFiles: org.gradle.api.file.ConfigurableFileCollection

  @get:org.gradle.api.tasks.Input
  abstract val ffmpegSourceDirPath: org.gradle.api.provider.Property<String>

  @get:org.gradle.api.tasks.Input
  abstract val targetAbis: org.gradle.api.provider.ListProperty<String>

  @get:org.gradle.api.tasks.Input
  abstract val sharedLibs: org.gradle.api.provider.ListProperty<String>

  @get:org.gradle.api.tasks.OutputDirectory
  abstract val outputDir: org.gradle.api.file.DirectoryProperty

  @org.gradle.api.tasks.TaskAction
  fun sync() {
    val outRoot = outputDir.get().asFile
    outRoot.deleteRecursively()
    outRoot.mkdirs()
    val thirdPartyRoot = File(ffmpegSourceDirPath.get())
    for (abi in targetAbis.get()) {
      val srcLibDir = File(thirdPartyRoot, "$abi/lib")
      if (!srcLibDir.isDirectory) {
        logger.warn(
          "FFmpeg 8.1.4 libs not found for $abi at ${srcLibDir.absolutePath}; " +
            "run scripts/build_ffmpeg_android.sh."
        )
        continue
      }
      val dstLibDir = File(outRoot, abi)
      dstLibDir.mkdirs()
      for (soName in sharedLibs.get()) {
        val srcSo = File(srcLibDir, soName)
        if (srcSo.isFile) {
          srcSo.copyTo(File(dstLibDir, soName), overwrite = true)
        }
      }
    }
  }
}

val syncFfmpegJniLibs = tasks.register<SyncFfmpegJniLibsTask>("syncFfmpegJniLibs") {
  group = "build"
  description = "Copies prebuilt unversioned FFmpeg 8.1.4 .so libraries for arm64-v8a into generated jniLibs."
  ffmpegLibFiles.from(fileTree(ffmpegThirdPartyDir) { include("arm64-v8a/lib/*.so") })
  ffmpegSourceDirPath.set(ffmpegThirdPartyDir.asFile.absolutePath)
  targetAbis.set(ffmpegTargetAbis)
  sharedLibs.set(ffmpegSharedLibs)
  outputDir.set(ffmpegJniLibsDir)
}

androidComponents {
  onVariants { variant ->
    variant.sources.jniLibs?.addGeneratedSourceDirectory(
      syncFfmpegJniLibs,
      SyncFfmpegJniLibsTask::outputDir,
    )
  }
}

val buildRustNativeLibs by tasks.registering(Exec::class) {
  group = "build"
  description = "Builds liboneforall_rust.so for arm64-v8a via cargo-ndk."
  workingDir = rustProjectDir.asFile

  inputs.dir(rustProjectDir.dir("src"))
  inputs.file(rustProjectDir.file("Cargo.toml"))
  inputs.file(rustProjectDir.file("build.rs"))
  val cargoLockFile = rustProjectDir.file("Cargo.lock").asFile
  if (cargoLockFile.isFile) {
    inputs.file(cargoLockFile)
  }
  val cargoConfigFile = rustProjectDir.file(".cargo/config.toml").asFile
  if (cargoConfigFile.isFile) {
    inputs.file(cargoConfigFile)
  }
  outputs.dir(jniLibsOutputDir.dir("arm64-v8a"))

  enabled = hasCargoToolchain
  if (!hasCargoToolchain) {
    logger.warn(
      "Disabling :app:buildRustNativeLibs because 'cargo' was not found on PATH or ~/.cargo/bin. " +
        "Install Rust and cargo-ndk to compile liboneforall_rust.so."
    )
  }

  commandLine(
    cargoExecutable?.absolutePath ?: "cargo",
    "ndk",
    "-t",
    "arm64-v8a",
    "-o",
    jniLibsOutputDir.asFile.absolutePath,
    "build",
    "--release",
  )
}

tasks.matching { task ->
  task.name.startsWith("merge") && task.name.endsWith("JniLibFolders")
}.configureEach {
  dependsOn(buildRustNativeLibs)
}

secrets {
  propertiesFileName = ".env"
  defaultPropertiesFileName = ".env.example"
  ignoreList.add("FIREBASE_APPCHECK_DEBUG_TOKEN")
}

googleServices {
  missingGoogleServicesStrategy = MissingGoogleServicesStrategy.WARN
}

dependencies {
  // Compose BOM + Material 3 Expressive 1.6.x
  implementation(platform(libs.androidx.compose.bom))
  implementation(libs.androidx.compose.ui)
  implementation(libs.androidx.compose.ui.graphics)
  implementation(libs.androidx.compose.ui.tooling.preview)
  implementation(libs.androidx.compose.material3)
  implementation(libs.androidx.compose.material3.windowsize)
  implementation(libs.androidx.compose.material.icons.core)
  implementation(libs.androidx.compose.material.icons.extended)

  // Thin Android framework glue (Activity, Core, SplashScreen, Baseline ProfileInstaller, WebKit)
  implementation(libs.androidx.activity.compose)
  implementation(libs.androidx.core.ktx)
  implementation(libs.androidx.core.splashscreen)
  implementation(libs.androidx.profileinstaller)
  implementation(libs.androidx.webkit)
  implementation(libs.androidx.swiperefreshlayout)
  implementation(libs.androidx.lifecycle.runtime.ktx)
  implementation(libs.androidx.lifecycle.runtime.compose)
  implementation(libs.androidx.lifecycle.viewmodel.compose)

  // Coroutines & minimal Kotlinx Serialization for coarse-grained JNI snapshot decoding
  implementation(libs.kotlinx.coroutines.core)
  implementation(libs.kotlinx.coroutines.android)
  implementation(libs.kotlinx.serialization.json)
  // BoringSSL/Conscrypt HTTP/2 + HTTP/1.1 ALPN streaming client for Stage 2 non-YouTube 403 recovery
  implementation(libs.okhttp)

  // YTDLnis YouTube engine: embedded CPython + yt-dlp + QuickJS (libqjs.so) ONLY.
  // Intentionally omits ffmpeg and aria2c artifacts (muxing uses native liboneforall_ffmpeg.so,
  // downloading uses our native Rust engine).
  implementation("io.github.junkfood02.youtubedl-android:library:0.18.1")

  // Test dependencies
  testImplementation(libs.junit)
  testImplementation(libs.androidx.junit)
  testImplementation(libs.androidx.core)
  testImplementation(libs.kotlinx.coroutines.test)
  testImplementation(libs.robolectric)
  testImplementation(libs.androidx.compose.ui.test.junit4)

  androidTestImplementation(platform(libs.androidx.compose.bom))
  androidTestImplementation(libs.androidx.compose.ui.test.junit4)
  androidTestImplementation(libs.androidx.espresso.core)
  androidTestImplementation(libs.androidx.junit)
  androidTestImplementation(libs.androidx.runner)

  debugImplementation(libs.androidx.compose.ui.tooling)
  debugImplementation(libs.androidx.compose.ui.test.manifest)
}
