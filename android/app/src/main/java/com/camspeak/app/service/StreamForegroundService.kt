package com.camspeak.app.service

import android.Manifest
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import androidx.core.content.ContextCompat
import com.camspeak.app.MainActivity
import com.camspeak.app.R
import com.camspeak.app.nativebridge.CamSpeakNative

/**
 * Foreground Service declaring `camera|microphone|mediaProjection` FGS types so Android 8-16
 * never throttles or kills live webcam, microphone, or screen-share streams in the background.
 *
 * Strictly obeys Android 14-16 FGS rules:
 * - Only requests `FOREGROUND_SERVICE_TYPE_CAMERA` / `MICROPHONE` when the corresponding runtime
 *   permissions are actually granted (and skips `CAMERA` for plain screen share without facecam).
 * - Promotes with `FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION` BEFORE calling `getMediaProjection()`.
 * - Uses progressive fallback around `startForeground()` so OEM while-in-use restrictions never
 *   crash the service or swallow MediaProjection startup silently.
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
        const val EXTRA_INCLUDE_CAMERA = "include_camera"

        @Volatile
        var isRunning: Boolean = false
        @Volatile
        var stoppedFromNotificationSeq: Long = 0L
        @Volatile
        var onStoppedFromNotification: (() -> Unit)? = null
        @Volatile
        var onProjectionReady: ((MediaProjection?, String?) -> Unit)? = null
    }

    private var wakeLock: PowerManager.WakeLock? = null
    private var projectionFgsActive: Boolean = false
    private var projectionIncludeCamera: Boolean = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        isRunning = true
        // Promote immediately in onCreate so Android 12+ never raises
        // ForegroundServiceDidNotStartInTimeException even if stopService arrives rapidly.
        // Start without CAMERA here so plain screen-share startup never triggers an
        // unnecessary CAMERA while-in-use check before onStartCommand applies the exact mask.
        promoteToForeground(
            statusText = "Encrypted camera and microphone stream active",
            includeMediaProjection = false,
            includeCamera = false,
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            promoteToForeground("Stopping stream...", includeMediaProjection = false, includeCamera = false)
            projectionFgsActive = false
            projectionIncludeCamera = false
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
            val includeCam = intent.getBooleanExtra(EXTRA_INCLUDE_CAMERA, false)
            val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
            @Suppress("DEPRECATION")
            val resultData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
            } else {
                intent.getParcelableExtra(EXTRA_RESULT_DATA)
            }

            projectionFgsActive = true
            projectionIncludeCamera = includeCam
            val fgsError = promoteToForeground(
                statusText = statusText,
                includeMediaProjection = true,
                includeCamera = includeCam,
            )
            acquireWakeLockIfNeeded()

            var projErr: String? = fgsError
            val projection = if (resultCode == Activity.RESULT_OK && resultData != null) {
                try {
                    val mpm = getSystemService(MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                    mpm.getMediaProjection(resultCode, resultData)
                } catch (e: Exception) {
                    projErr = e.message ?: e.javaClass.simpleName
                    null
                }
            } else {
                projErr = "Screen capture permission intent was empty."
                null
            }
            Handler(Looper.getMainLooper()).post {
                onProjectionReady?.invoke(projection, projErr)
            }
            return START_STICKY
        }

        if (intent?.action == ACTION_STOP_PROJECTION) {
            projectionFgsActive = false
            projectionIncludeCamera = false
            val statusText = intent.getStringExtra(EXTRA_STATUS)
                ?: "Encrypted camera and microphone stream active"
            promoteToForeground(statusText, includeMediaProjection = false, includeCamera = true)
            return START_STICKY
        }

        val statusText = intent?.getStringExtra(EXTRA_STATUS)
            ?: "Encrypted camera and microphone stream active"
        val defaultIncludeCam = if (projectionFgsActive) projectionIncludeCamera else true
        val includeCam = intent?.getBooleanExtra(EXTRA_INCLUDE_CAMERA, defaultIncludeCam) ?: defaultIncludeCam
        promoteToForeground(
            statusText = statusText,
            includeMediaProjection = projectionFgsActive,
            includeCamera = includeCam,
        )
        acquireWakeLockIfNeeded()
        return START_STICKY
    }

    private fun acquireWakeLockIfNeeded() {
        if (wakeLock == null) {
            try {
                val pm = getSystemService(POWER_SERVICE) as PowerManager
                wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "CamSpeak::StreamLock").apply {
                    setReferenceCounted(false)
                    acquire(12 * 60 * 60 * 1000L)
                }
            } catch (_: Exception) {
            }
        }
    }

    private fun promoteToForeground(
        statusText: String,
        includeMediaProjection: Boolean,
        includeCamera: Boolean,
    ): String? {
        ensureChannel()
        val notif = buildNotification(statusText)
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            startForeground(NOTIF_ID, notif)
            return null
        }

        val hasCamPerm = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        val hasMicPerm = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED

        val masks = mutableListOf<Int>()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            var full = 0
            if (includeMediaProjection) full = full or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            if (includeCamera && hasCamPerm) full = full or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
            if (hasMicPerm) full = full or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            if (full != 0) masks.add(full)

            // Fallback masks if Android 14-16 while-in-use state temporarily rejects CAMERA during transition.
            if (includeMediaProjection) {
                if (hasMicPerm) {
                    masks.add(ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
                }
                masks.add(ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
            }
            if (hasMicPerm) {
                masks.add(ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
            }
            if (hasCamPerm) {
                masks.add(ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA)
            }
        } else {
            if (includeMediaProjection) {
                masks.add(ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
            }
            masks.add(0)
        }

        var lastErr: String? = null
        for (mask in masks.distinct()) {
            try {
                startForeground(NOTIF_ID, notif, mask)
                return null
            } catch (e: Exception) {
                lastErr = e.message ?: e.javaClass.simpleName
            }
        }
        return lastErr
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
