package com.camspeak.app.service

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import com.camspeak.app.MainActivity
import com.camspeak.app.R
import com.camspeak.app.nativebridge.CamSpeakNative

/**
 * Foreground Service declaring `camera|microphone|mediaProjection` FGS types so Android 12-16
 * never throttles or kills live webcam, microphone, or screen-share streams in the background.
 *
 * Strictly obeys Android 14+ MediaProjection FGS ordering: calls `startForeground(...,
 * FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)` immediately BEFORE calling `getMediaProjection()`.
 */
class StreamForegroundService : Service() {
    companion object {
        const val CHANNEL_ID = "camspeak_live_stream"
        const val NOTIF_ID = 4782
        const val ACTION_STOP = "com.camspeak.app.ACTION_STOP"
        const val ACTION_START_PROJECTION = "com.camspeak.app.ACTION_START_PROJECTION"
        const val ACTION_STOP_PROJECTION = "com.camspeak.app.ACTION_STOP_PROJECTION"
        const val EXTRA_STATUS = "status_text"
        const val EXTRA_RESULT_CODE = "mp_result_code"
        const val EXTRA_RESULT_DATA = "mp_result_data"
        @Volatile
        var isRunning: Boolean = false
        @Volatile
        var stoppedFromNotificationSeq: Long = 0L
        @Volatile
        var onStoppedFromNotification: (() -> Unit)? = null
        @Volatile
        var onProjectionReady: ((MediaProjection?) -> Unit)? = null
    }

    private var wakeLock: PowerManager.WakeLock? = null
    private var projectionFgsActive: Boolean = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        isRunning = true
        // Promote immediately in onCreate so Android 12+ never raises
        // ForegroundServiceDidNotStartInTimeException even if stopService arrives rapidly.
        promoteToForeground("Encrypted camera and microphone stream active", includeMediaProjection = false)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            promoteToForeground("Stopping stream...", includeMediaProjection = false)
            projectionFgsActive = false
            CamSpeakNative.nativeDisconnect("Stopped from notification")
            stoppedFromNotificationSeq += 1L
            Handler(Looper.getMainLooper()).post {
                onStoppedFromNotification?.invoke()
            }
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }

        if (intent?.action == ACTION_START_PROJECTION) {
            val statusText = intent.getStringExtra(EXTRA_STATUS)
                ?: "Sharing Android screen and microphone"
            val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
            @Suppress("DEPRECATION")
            val resultData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
            } else {
                intent.getParcelableExtra(EXTRA_RESULT_DATA)
            }

            projectionFgsActive = true
            promoteToForeground(statusText, includeMediaProjection = true)
            acquireWakeLockIfNeeded()

            val projection = if (resultCode == Activity.RESULT_OK && resultData != null) {
                try {
                    val mpm = getSystemService(MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                    mpm.getMediaProjection(resultCode, resultData)
                } catch (_: Exception) {
                    null
                }
            } else {
                null
            }
            Handler(Looper.getMainLooper()).post {
                onProjectionReady?.invoke(projection)
            }
            return START_STICKY
        }

        if (intent?.action == ACTION_STOP_PROJECTION) {
            projectionFgsActive = false
            val statusText = intent.getStringExtra(EXTRA_STATUS)
                ?: "Encrypted camera and microphone stream active"
            promoteToForeground(statusText, includeMediaProjection = false)
            return START_STICKY
        }

        val statusText = intent?.getStringExtra(EXTRA_STATUS)
            ?: "Encrypted camera and microphone stream active"
        promoteToForeground(statusText, includeMediaProjection = projectionFgsActive)
        acquireWakeLockIfNeeded()
        return START_STICKY
    }

    private fun acquireWakeLockIfNeeded() {
        if (wakeLock == null) {
            val pm = getSystemService(POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "CamSpeak::StreamLock").apply {
                setReferenceCounted(false)
                acquire(12 * 60 * 60 * 1000L)
            }
        }
    }

    private fun promoteToForeground(statusText: String, includeMediaProjection: Boolean) {
        ensureChannel()
        val notif = buildNotification(statusText)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val fgsType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                var mask = ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA or
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
                if (includeMediaProjection) {
                    mask = mask or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
                }
                mask
            } else if (includeMediaProjection) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            } else {
                0
            }
            startForeground(NOTIF_ID, notif, fgsType)
        } else {
            startForeground(NOTIF_ID, notif)
        }
    }

    override fun onDestroy() {
        isRunning = false
        try {
            if (wakeLock?.isHeld == true) wakeLock?.release()
        } catch (_: Exception) {
        }
        wakeLock = null
        super.onDestroy()
    }

    private fun ensureChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val mgr = getSystemService(NotificationManager::class.java)
            val ch = NotificationChannel(
                CHANNEL_ID,
                "CamSpeak Live Stream",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = "Active encrypted phone camera and microphone stream"
                setShowBadge(false)
            }
            mgr.createNotificationChannel(ch)
        }
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, StreamForegroundService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
                .setContentTitle("CamSpeak active")
                .setContentText(text)
                .setSmallIcon(R.drawable.ic_launcher_foreground)
                .setOngoing(true)
                .setContentIntent(openIntent)
                .addAction(Notification.Action.Builder(null, "Stop", stopIntent).build())
                .build()
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
                .setContentTitle("CamSpeak active")
                .setContentText(text)
                .setSmallIcon(R.drawable.ic_launcher_foreground)
                .setOngoing(true)
                .setContentIntent(openIntent)
                .build()
        }
    }
}
