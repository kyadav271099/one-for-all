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

# Required metadata attributes for Kotlinx Serialization & @JavascriptInterface annotations
-keepattributes RuntimeVisibleAnnotations,AnnotationDefault,Signature,InnerClasses,EnclosingMethod

# Aggressive R8 Full Mode class merging & package flattening
-repackageclasses 'o'
-allowaccessmodification

# ------------------------------------------------------------------------------
# 1. Surgical JNI Safety (Exact Native Bridge Classes & Native Methods Only)
#    Preserves nativeOnNetworkAvailable, nativeUpdateWebViewYouTubeSession,
#    nativeProbeDownloadUrl, nativeRenameTask, etc.
# ------------------------------------------------------------------------------
-keep,includedescriptorclasses class com.oneforall.oneforall.nativebridge.NativeRustBridge {
    native <methods>;
    public static java.lang.String decipherYouTubeUrlsFromNative(java.lang.String, java.lang.String);
    public static boolean requestYouTubeWebViewSessionFromNative(java.lang.String);
}
-keep,includedescriptorclasses class com.oneforall.oneforall.nativebridge.NativeCppBridge {
    native <methods>;
}

# ------------------------------------------------------------------------------
# 2. Surgical WebView @JavascriptInterface Safety
#    Preserves SPA URL bar hooks, YouTube player session bridge, media sniffing,
#    visitorData capture, and Proton Drive Blob bridge under R8 full mode
# ------------------------------------------------------------------------------
-keepclassmembers,includedescriptorclasses class * {
    @android.webkit.JavascriptInterface <methods>;
}
-keepclassmembers,includedescriptorclasses class com.oneforall.oneforall.ui.browser.BrowserTabManager$BrowserJsBridge {
    public void onUrlChanged(java.lang.String);
    public void onVisitorData(java.lang.String);
    public void onYouTubeSessionCaptured(java.lang.String);
    public void onYouTubeSession(java.lang.String);
    public void onMediaSniffed(java.lang.String, java.lang.String);
    public void onBlobDownloaded(java.lang.String, java.lang.String, java.lang.String);
}
-keepclassmembers,includedescriptorclasses class com.oneforall.oneforall.bridge.YouTubeWebViewBridge$OffscreenSessionJsBridge {
    public void onUrlChanged(java.lang.String);
    public void onVisitorData(java.lang.String);
    public void onYouTubeSessionCaptured(java.lang.String);
    public void onYouTubeSession(java.lang.String);
    public void onMediaSniffed(java.lang.String, java.lang.String);
    public void onBlobDownloaded(java.lang.String, java.lang.String, java.lang.String);
}
-keep class android.webkit.JavascriptInterface

# Surgical androidx.webkit boundary interface safety (WebViewCompat, ServiceWorkerControllerCompat, ProxyController)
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
