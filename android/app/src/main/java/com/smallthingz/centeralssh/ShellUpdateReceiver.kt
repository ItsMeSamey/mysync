package com.smallthingz.centeralssh

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

class ShellUpdateReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_MY_PACKAGE_REPLACED) ShellHostService.restoreAfterUpdate(context)
    }
}
