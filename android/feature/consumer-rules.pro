# xterm calls these methods by name after the main app's release shrinking.
-keepclassmembers class com.smallthingz.centeralssh.** {
    @android.webkit.JavascriptInterface <methods>;
}

