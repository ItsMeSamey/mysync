# WorkManager persists this class name across process death and app updates.
-keep class com.smallthingz.centeralsync.SyncWorker {
    public <init>(android.content.Context, androidx.work.WorkerParameters);
}

