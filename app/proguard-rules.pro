# ==============================================================================
# R8 Full-Mode ProGuard Rules for One for all (com.oneforall.oneforall)
# ==============================================================================

# Preserve stack trace line numbers with scrubbed source file names
-keepattributes SourceFile,LineNumberTable,*Annotation*,Signature,InnerClasses,EnclosingMethod
-renamesourcefileattribute SourceFile

# Aggressive R8 optimization & repackaging for minimal Kotlin/Compose overhead
-repackageclasses 'o'
-allowaccessmodification
-optimizationpasses 5

# ------------------------------------------------------------------------------
# 1. JNI Bridge Classes, Native Entry Points & Native-to-JVM Callbacks
# ------------------------------------------------------------------------------
-keep class com.oneforall.oneforall.nativebridge.** { *; }
-keepclassmembers class com.oneforall.oneforall.nativebridge.** {
    native <methods>;
    public <methods>;
    public <fields>;
}

# Preserve every class holding JNI native methods across the app package
-keepclasseswithmembernames,includedescriptorclasses class com.oneforall.oneforall.** {
    native <methods>;
}

# Preserve classes and members annotated with @androidx.annotation.Keep (native callbacks)
-keep @androidx.annotation.Keep class * { *; }
-keepclassmembers class * {
    @androidx.annotation.Keep <fields>;
    @androidx.annotation.Keep <methods>;
}

# Preserve WebView JavaScript interfaces (lazy-initialized browser host)
-keepclassmembers class com.oneforall.oneforall.** {
    @android.webkit.JavascriptInterface <methods>;
}

# Preserve Android entry points referenced from AndroidManifest.xml
-keep class com.oneforall.oneforall.OneForAllApp { *; }
-keep class com.oneforall.oneforall.ui.MainActivity { *; }
-keep class com.oneforall.oneforall.service.DownloadForegroundService { *; }

# ------------------------------------------------------------------------------
# 2. Kotlinx Serialization (Coarse-Grained JNI Snapshot Payloads)
# ------------------------------------------------------------------------------
-keepattributes RuntimeVisibleAnnotations,AnnotationDefault
-dontnote kotlinx.serialization.AnnotationsKt

-keepclassmembers class kotlinx.serialization.json.** {
    *** Companion;
}
-keepclasseswithmembers class kotlinx.serialization.json.** {
    kotlinx.serialization.KSerializer serializer(...);
}
-keep,includedescriptorclasses class com.oneforall.oneforall.**$$serializer { *; }
-keepclassmembers class com.oneforall.oneforall.** {
    *** Companion;
}
-keepclasseswithmembers class com.oneforall.oneforall.** {
    kotlinx.serialization.KSerializer serializer(...);
}

# ------------------------------------------------------------------------------
# 3. Strip Verbose Logging & Kotlin Intrinsics Null-Check Strings in Release
# ------------------------------------------------------------------------------
-assumenosideeffects class android.util.Log {
    public static boolean isLoggable(java.lang.String, int);
    public static int v(...);
    public static int d(...);
    public static int i(...);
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

# Suppress benign warnings from optional AndroidX/Coroutines reflection checks
-dontwarn kotlinx.coroutines.debug.**
-dontwarn org.codehaus.mojo.animal_sniffer.IgnoreJRERequirement
