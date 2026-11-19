# Keep kotlinx.serialization serializers
-keepattributes *Annotation*, InnerClasses
-dontnote kotlinx.serialization.AnnotationsKt
-keepclassmembers class kotlinx.serialization.json.** { *** Companion; }
-keepclasseswithmembers class kotlinx.serialization.json.** { kotlinx.serialization.KSerializer serializer(...); }
-keep,includedescriptorclasses class com.opicp2aa.companion.**$$serializer { *; }
-keepclassmembers class com.opicp2aa.companion.** { *** Companion; }
-keepclasseswithmembers class com.opicp2aa.companion.** { kotlinx.serialization.KSerializer serializer(...); }
