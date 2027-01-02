# ==============================================================================
# Surgical R8 Full Mode Rules for One for all (com.oneforall.oneforall)
#
# Invariants:
# - NO -dontoptimize, NO -dontobfuscate, NO broad -keep class com.oneforall.** { *; }
# - Preserves exact JNI symbols, WebView @JavascriptInterface bridges, Kotlinx
#   Serialization DTO serializers, Coroutines dispatchers, and retraceable stack traces.
# ==============================================================================

# Retraceable release stack traces with minimal DEX string overhead
-keepattributes SourceFile,LineNumberTable
-renamesourcefileattribute SourceFile

# Required metadata attributes for Kotlinx Serialization, @JavascriptInterface, and ART annotations
-keepattributes RuntimeVisibleAnnotations,RuntimeInvisibleAnnotations,AnnotationDefault,Signature,InnerClasses,EnclosingMethod

# Preserve ART @CriticalNative / @FastNative optimization annotations (RetentionPolicy.CLASS)
-keep class dalvik.annotation.optimization.CriticalNative
-keep class dalvik.annotation.optimization.FastNative
-dontwarn dalvik.annotation.optimization.CriticalNative
-dontwarn dalvik.annotation.optimization.FastNative

# Aggressive R8 Full Mode class merging & package flattening
-repackageclasses 'o'
-allowaccessmodification

# ------------------------------------------------------------------------------
# 1. Surgical JNI Safety (Exact Native Bridge Classes & Native Methods Only)
#    Preserves JNI_OnLoad RegisterNatives bindings, DirectByteBuffer snapshot
#    writer, fast AdBlock hook, and Rust -> Kotlin yt-dlp callbacks.
# ------------------------------------------------------------------------------
-keep,includedescriptorclasses class com.oneforall.oneforall.nativebridge.NativeRustBridge {
    @dalvik.annotation.optimization.CriticalNative static native <methods>;
    @dalvik.annotation.optimization.FastNative static native <methods>;
    native <methods>;
    @androidx.annotation.Keep <methods>;
    public static native int nativeUpdateYoutubeSession(java.lang.String, java.lang.String, java.lang.String, java.lang.String);
    public static native int nativeIngestLiveYoutubeStream(java.lang.String, java.lang.String, java.lang.String);
    public static java.lang.String fetchYtDlpInfoJsonFromNative(java.lang.String, java.lang.String, int);
    public static java.lang.String runYtDlpTrackDownloadFromNative(java.lang.String, java.lang.String, java.lang.String, java.lang.String, boolean, java.lang.String);
    public static void cancelYtDlpProcessFromNative(java.lang.String);
    public static void setYtDlpVideoPinnedFromNative(java.lang.String, boolean);
}
-keepclassmembers,includedescriptorclasses class com.oneforall.oneforall.nativebridge.NativeRustBridge {
    public static java.lang.String fetchUrlViaAndroidHttpFromNative(java.lang.String, java.lang.String, boolean);
    public static java.lang.String conscryptDownloadToFileFromNative(java.lang.String, java.lang.String, java.lang.String, java.lang.String, long, boolean);
    public static void prewarmEjsBundleFromNative(java.lang.String, java.lang.String);
    public static void onDownloadFileCompleted(java.lang.String, java.lang.String, java.lang.String);
}
-dontwarn okhttp3.**
-dontwarn okio.**
-dontwarn org.conscrypt.**
-dontwarn org.openjsse.**
-dontwarn org.bouncycastle.**
-keep,includedescriptorclasses class com.oneforall.oneforall.nativebridge.NativeCppBridge {
    native <methods>;
    public static native int nativeMuxAdaptiveFiles(java.lang.String, java.lang.String, java.lang.String, boolean);
}

# Surgical youtubedl-android library rules (embedded CPython + yt-dlp + QuickJS only)
-keep class com.yausername.youtubedl_android.** { *; }
-dontwarn com.yausername.youtubedl_android.**
-dontwarn org.apache.commons.compress.**

# ------------------------------------------------------------------------------
# 2. Surgical WebView @JavascriptInterface Safety
#    Preserves lightweight SPA URL observer and Proton Drive Blob bridge under R8 full mode
# ------------------------------------------------------------------------------
-keepclassmembers,includedescriptorclasses class * {
    @android.webkit.JavascriptInterface <methods>;
}
-keepclassmembers,includedescriptorclasses class com.oneforall.oneforall.ui.browser.BrowserTabManager$BrowserJsBridge {
    public void onUrlChanged(java.lang.String);
    public void onBlobDownloaded(java.lang.String, java.lang.String, java.lang.String);
    public void setPageScrollTopZero(boolean);
    public void onMediaStreamDetected(java.lang.String, java.lang.String, java.lang.String, java.lang.String);
    public void onUniversalAssetsDetected(java.lang.String, java.lang.String, java.lang.String);
}
-keepclassmembers,includedescriptorclasses class com.oneforall.oneforall.ui.browser.BrowserTabManager$OneForAllYtHook {
    public void onPlayerResponse(java.lang.String, java.lang.String, java.lang.String);
    public void onSessionTokens(java.lang.String, java.lang.String, java.lang.String);
    public void onPoTokenDetected(java.lang.String, java.lang.String, java.lang.String);
    public void onYoutubePoToken(java.lang.String, java.lang.String);
    public void onYoutubeLiveStream(java.lang.String, java.lang.String);
    public void onVideoPlaybackDiagnostic(java.lang.String, java.lang.String, java.lang.String, boolean, int, java.lang.String, java.lang.String, java.lang.String);
}
-keep class android.webkit.JavascriptInterface

# Surgical androidx.webkit boundary interface safety (ProxyController, WebSettingsCompat)
-keep interface org.chromium.support_lib_boundary.** { *; }
-dontwarn org.chromium.support_lib_boundary.**

# ------------------------------------------------------------------------------
# 3. Surgical Kotlinx Serialization Safety (R8 Full Mode)
#    Keeps ONLY Companion, serializer(), and $$serializer on @Serializable DTOs
# ------------------------------------------------------------------------------
-dontnote kotlinx.serialization.AnnotationsKt

-if @kotlinx.serialization.Serializable class **
-keepclassmembers class <1> {
    static <1>$Companion Companion;
}

-if @kotlinx.serialization.Serializable class **
-keepclasseswithmembers class <1>$Companion {
    kotlinx.serialization.KSerializer serializer(...);
}

-if @kotlinx.serialization.Serializable class **
-keep,includedescriptorclasses class <1>$$serializer {
    *;
}

-keepclassmembers class kotlinx.serialization.json.** {
    *** Companion;
}
-keepclasseswithmembers class kotlinx.serialization.json.** {
    kotlinx.serialization.KSerializer serializer(...);
}

# ------------------------------------------------------------------------------
# 4. Minimal Kotlinx Coroutines Volatile & MainDispatcherFactory Safety
# ------------------------------------------------------------------------------
-keepclassmembers class kotlinx.coroutines.** {
    volatile <fields>;
}
-keepnames class kotlinx.coroutines.internal.MainDispatcherFactory {}
-keepnames class kotlinx.coroutines.CoroutineExceptionHandler {}
-keepclassmembers class kotlinx.coroutines.android.AndroidDispatcherFactory {
    public <init>();
}
-dontwarn kotlinx.coroutines.debug.**
-dontwarn org.codehaus.mojo.animal_sniffer.IgnoreJRERequirement

# ------------------------------------------------------------------------------
# 5. Strip Verbose / Debug Logs & Kotlin Null-Check Strings in Release DEX
#    (Preserves Log.i, Log.w, and Log.e for production diagnostics)
# ------------------------------------------------------------------------------
-assumenosideeffects class android.util.Log {
    public static boolean isLoggable(java.lang.String, int);
    public static int v(...);
    public static int d(...);
}

-assumenosideeffects class kotlin.jvm.internal.Intrinsics {
    public static void checkNotNull(java.lang.Object);
    public static void checkNotNull(java.lang.Object, java.lang.String);
    public static void checkExpressionValueIsNotNull(java.lang.Object, java.lang.String);
    public static void checkNotNullExpressionValue(java.lang.Object, java.lang.String);
    public static void checkParameterIsNotNull(java.lang.Object, java.lang.String);
    public static void checkNotNullParameter(java.lang.Object, java.lang.String);
    public static void checkReturnedValueIsNotNull(java.lang.Object, java.lang.String);
    public static void checkFieldIsNotNull(java.lang.Object, java.lang.String);
}
