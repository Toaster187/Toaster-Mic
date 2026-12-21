package de.toaster.mic;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.Build;

/**
 * Restores Always-On after a phone restart and after an app update (both end
 * the standby service). Android 11+ grants a microphone service started from
 * the background no microphone access, so there one tap on a notification
 * restores the standby; Android 9/10 resume directly.
 */
public class BootReceiver extends BroadcastReceiver {
    @Override public void onReceive(Context c, Intent intent) {
        String action = intent.getAction();
        boolean relevant = Intent.ACTION_BOOT_COMPLETED.equals(action) || Intent.ACTION_MY_PACKAGE_REPLACED.equals(action);
        if (!relevant || !Prefs.bool(c, "always_on")) return;
        if (canResumeInBackground()) {
            try {
                c.startForegroundService(new Intent(c, MicService.class).setAction(MicService.STANDBY));
                return;
            } catch (RuntimeException ignored) { }
        }
        notifyReady(c);
    }

    /** Before Android 11 a background-started service may still use the microphone. */
    static boolean canResumeInBackground() { return Build.VERSION.SDK_INT < 30; }

    /** Asks the user for the one tap Android requires before mic access from the background. */
    static void notifyReady(Context c) {
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel("ready", "Bereitschaft", NotificationManager.IMPORTANCE_DEFAULT));
        PendingIntent standby = PendingIntent.getForegroundService(c, 3,
            new Intent(c, MicService.class).setAction(MicService.STANDBY), PendingIntent.FLAG_IMMUTABLE);
        nm.notify(8126, new Notification.Builder(c, "ready")
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setContentTitle("Toaster Mic bereitstellen")
            .setContentText("Tippen, damit der PC das Handy-Mikrofon wieder wecken kann.")
            .setContentIntent(standby).setAutoCancel(true).build());
    }
}
