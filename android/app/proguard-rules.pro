# R8 rules for the release build.
#
# Most of what must survive is kept already: the activity, services, receiver and
# provider through the manifest; OkHttp, Firebase and kotlinx.serialization ship their own
# rules. The app parses JSON by hand (no @Serializable classes, no reflection).

# Stack traces in crash reports stay readable (with the mapping file the release keeps).
-keepattributes SourceFile,LineNumberTable,Signature,InnerClasses,EnclosingMethod,*Annotation*
-renamesourcefileattribute SourceFile

# The notification actions and FCM service are found by name from intents and the manifest.
-keep class com.christoffermattssonlangseth.styrman.StyrmanMessagingService { *; }
-keep class com.christoffermattssonlangseth.styrman.PermissionActionReceiver { *; }

# OkHttp's optional TLS providers, absent on Android.
-dontwarn org.bouncycastle.jsse.**
-dontwarn org.conscrypt.**
-dontwarn org.openjsse.**
