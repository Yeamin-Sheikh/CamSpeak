package com.camspeak.app

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Matrix
import android.graphics.RectF
import android.graphics.SurfaceTexture
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.view.OrientationEventListener
import android.view.TextureView
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import com.camspeak.app.capture.AudioCapturer
import com.camspeak.app.capture.CameraEncoder
import com.camspeak.app.capture.CameraInfoItem
import com.camspeak.app.capture.CapabilityProbe
import com.camspeak.app.capture.PipCorner
import com.camspeak.app.capture.ScreenShareEncoder
import com.camspeak.app.nativebridge.CamSpeakNative
import com.camspeak.app.service.StreamForegroundService
import com.camspeak.app.theme.CamSpeakPalette
import com.camspeak.app.theme.CamSpeakTheme
import com.camspeak.app.theme.JetBrainsMono
import com.camspeak.app.theme.PlusJakartaSans
import com.camspeak.app.update.UpdateInfo
import com.camspeak.app.update.UpdateManager
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

data class DiscoveredPc(val hostName: String, val ip: String, val port: Int)

data class DiagnosticBanner(
    val code: String,
    val title: String,
    val reason: String,
    val suggestion: String,
)

class MainActivity : ComponentActivity() {
    private val prefs by lazy { getSharedPreferences("camspeak_prefs", Context.MODE_PRIVATE) }

    // Observable UI state
    private var hasPermissions by mutableStateOf(false)
    private var cameras by mutableStateOf<List<CameraInfoItem>>(emptyList())
    private var activeCameraId by mutableStateOf("0")
    private var activeWidth by mutableIntStateOf(1280)
    private var activeHeight by mutableIntStateOf(720)
    private var activeFps by mutableIntStateOf(30)
    private var activeBitrateKbps by mutableIntStateOf(4500)
    private var orientationMode by mutableStateOf("auto") // "auto", "landscape", "portrait", "manual"
    private var rotationDeg by mutableIntStateOf(90)
    private var sensorBucketDeg by mutableIntStateOf(0) // 0, 90, 180, 270 physical phone tilt
    private var mirrorVideo by mutableStateOf(true)
    private var torchOn by mutableStateOf(false)
    private var videoPaused by mutableStateOf(false)
    private var audioMuted by mutableStateOf(false)
    private var audioLevel by mutableFloatStateOf(0f)

    private var mode by mutableStateOf("usb") // "usb" or "wifi"
    private var hostIp by mutableStateOf("192.168.1.10")
    private var portText by mutableStateOf("47820")
    private var pinText by mutableStateOf("")
    private var autoConnectEnabled by mutableStateOf(true)
    private var userManuallyDisconnected by mutableStateOf(false)
    private var qrScanning by mutableStateOf(false)

    private var connectionState by mutableStateOf("disconnected")
    private var connectedHostName by mutableStateOf("")
    private var activeTransport by mutableStateOf("")
    private var rttMs by mutableIntStateOf(0)
    private var bitrateKbps by mutableIntStateOf(0)
    private var framesSent by mutableLongStateOf(0L)
    private var discoveredPcs by mutableStateOf<List<DiscoveredPc>>(emptyList())
    private var discovering by mutableStateOf(false)
    private var diagnostic by mutableStateOf<DiagnosticBanner?>(null)

    // Cloudflare update state
    private var updateInfo by mutableStateOf<UpdateInfo?>(null)
    private var updateStatusNote by mutableStateOf<String?>(null)
    private var checkingUpdates by mutableStateOf(false)
    private var installingUpdate by mutableStateOf(false)

    // Screen share + optional corner facecam PiP state
    private var streamSource by mutableStateOf("camera") // "camera", "screen", "screen_pip"
    private var pipCorner by mutableStateOf(PipCorner.BOTTOM_RIGHT)
    private var facecamFacing by mutableStateOf("front") // "front" or "back"
    private var pendingScreenSource: String = "screen_pip"
    private var screenRotationDeg by mutableIntStateOf(0)
    private var screenMirror by mutableStateOf(false)

    private var cameraEncoder: CameraEncoder? = null
    private var screenShareEncoder: ScreenShareEncoder? = null
    private var audioCapturer: AudioCapturer? = null
    private var orientationListener: OrientationEventListener? = null
    private var pendingAutoConnect: Boolean = false
    private var lastHandledNotifStopSeq: Long = 0L

    private val screenCaptureLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        if (result.resultCode == Activity.RESULT_OK && result.data != null) {
            val targetSource = pendingScreenSource
            // Release Camera2 first so ScreenShareEncoder can acquire front/back facecam cleanly.
            cameraEncoder?.stop()
            StreamForegroundService.onProjectionReady = { projection, errReason ->
                StreamForegroundService.onProjectionReady = null
                if (projection != null) {
                    startScreenSharePipeline(projection, withFacecam = (targetSource == "screen_pip"))
                } else {
                    diagnostic = DiagnosticBanner(
                        code = "CS-CAM-402",
                        title = "Screen capture unavailable",
                        reason = errReason ?: "Android could not create a MediaProjection session.",
                        suggestion = "Keep CamSpeak in the foreground, tap Screen again, and allow screen sharing.",
                    )
                    resumeCameraAfterScreenShare()
                }
            }
            val projIntent = Intent(this, StreamForegroundService::class.java).apply {
                action = StreamForegroundService.ACTION_START_PROJECTION
                putExtra(
                    StreamForegroundService.EXTRA_STATUS,
                    if (targetSource == "screen_pip") "Sharing Android screen with corner facecam"
                    else "Sharing Android screen",
                )
                putExtra(StreamForegroundService.EXTRA_INCLUDE_CAMERA, targetSource == "screen_pip")
                putExtra(StreamForegroundService.EXTRA_RESULT_CODE, result.resultCode)
                putExtra(StreamForegroundService.EXTRA_RESULT_DATA, result.data)
            }
            // Post to decorView so Android 14-16 finishes resuming MainActivity after the system
            // MediaProjection dialog closes before starting the mediaProjection foreground service.
            window.decorView.post {
                try {
                    if (StreamForegroundService.isRunning) {
                        startService(projIntent)
                    } else {
                        ContextCompat.startForegroundService(this, projIntent)
                    }
                } catch (e: Exception) {
                    StreamForegroundService.onProjectionReady = null
                    diagnostic = DiagnosticBanner(
                        code = "CS-CAM-402",
                        title = "Screen share blocked",
                        reason = e.message ?: "Foreground service start failed.",
                        suggestion = "Keep CamSpeak in the foreground when starting screen share.",
                    )
                    resumeCameraAfterScreenShare()
                }
            }
        }
    }

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { results ->
        val camOk = results[Manifest.permission.CAMERA] == true ||
            ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        val micOk = results[Manifest.permission.RECORD_AUDIO] == true ||
            ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        hasPermissions = camOk && micOk
        if (hasPermissions) {
            diagnostic = null
            initCaptureHardware()
            if (pendingAutoConnect) {
                pendingAutoConnect = false
                startStreamConnection()
            }
        } else {
            diagnostic = DiagnosticBanner(
                code = "CS-PERM-001",
                title = "Camera and microphone permissions required",
                reason = "CamSpeak cannot capture video or audio until Android grants Camera and Record Audio access.",
                suggestion = "Tap Grant camera and mic access below or enable both in Android App Settings.",
            )
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        mode = prefs.getString("mode", "usb") ?: "usb"
        hostIp = prefs.getString("host_ip", "192.168.1.10") ?: "192.168.1.10"
        portText = prefs.getString("port", "47820") ?: "47820"
        pinText = prefs.getString("pin", "") ?: ""
        orientationMode = prefs.getString("orientation_mode", "auto") ?: "auto"
        autoConnectEnabled = prefs.getBoolean("auto_connect", true)
        mirrorVideo = prefs.getBoolean("mirror_video", true)
        videoPaused = prefs.getBoolean("video_paused", false)
        audioMuted = prefs.getBoolean("audio_muted", false)
        activeWidth = prefs.getInt("video_width", 1280)
        activeHeight = prefs.getInt("video_height", 720)
        activeFps = prefs.getInt("video_fps", 30)
        activeBitrateKbps = if (activeWidth >= 1920) 6500 else 4500
        pipCorner = PipCorner.fromKey(prefs.getString("pip_corner", PipCorner.BOTTOM_RIGHT.key))
        facecamFacing = prefs.getString("facecam_facing", "front") ?: "front"

        // Clean up any older downloaded update APKs left from prior in-app upgrades.
        UpdateManager.cleanupOldUpdates(this)
        lastHandledNotifStopSeq = StreamForegroundService.stoppedFromNotificationSeq
        StreamForegroundService.onStoppedFromNotification = {
            syncStoppedFromNotification()
        }

        setupOrientationSensor()
        handleLaunchIntent(intent)
        checkOrRequestPermissions()

        setContent {
            CamSpeakTheme {
                CamSpeakPhoneScreen()
            }
        }
    }

    override fun onResume() {
        super.onResume()
        if (StreamForegroundService.stoppedFromNotificationSeq != lastHandledNotifStopSeq) {
            syncStoppedFromNotification()
        }
        // Re-check runtime permissions in case the user granted Camera or Mic in Android App Settings.
        val camOk = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        val micOk = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        hasPermissions = camOk && micOk
        if (hasPermissions && (cameras.isEmpty() || cameraEncoder == null || audioCapturer == null)) {
            initCaptureHardware()
            if (connectionState == "streaming") {
                CamSpeakNative.nativeSendCapabilities(currentCapsJson())
            }
        }
    }

    private fun syncStoppedFromNotification() {
        lastHandledNotifStopSeq = StreamForegroundService.stoppedFromNotificationSeq
        stopStreamConnection("Stopped from notification", manual = true, stopFgs = false)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleLaunchIntent(intent)
        if (pendingAutoConnect && hasPermissions) {
            pendingAutoConnect = false
            startStreamConnection()
        }
    }

    override fun onDestroy() {
        StreamForegroundService.onStoppedFromNotification = null
        StreamForegroundService.onProjectionReady = null
        orientationListener?.disable()
        stopStreamConnection("App closed", manual = false)
        screenShareEncoder?.stop()
        cameraEncoder?.stop()
        audioCapturer?.stop()
        super.onDestroy()
    }

    private fun setupOrientationSensor() {
        val listener = object : OrientationEventListener(this) {
            override fun onOrientationChanged(deg: Int) {
                if (deg == ORIENTATION_UNKNOWN) return
                // Hysteresis around 0, 90, 180, 270 prevents jitter near 45-degree tilt boundaries.
                val nextBucket = when {
                    deg >= 335 || deg <= 25 -> 0
                    deg in 65..115 -> 90
                    deg in 155..205 -> 180
                    deg in 245..295 -> 270
                    else -> sensorBucketDeg
                }
                if (nextBucket != sensorBucketDeg) {
                    sensorBucketDeg = nextBucket
                    if (orientationMode == "auto") {
                        recomputeEffectiveRotation(pushCaps = true)
                    }
                }
            }
        }
        if (listener.canDetectOrientation()) {
            listener.enable()
            orientationListener = listener
        }
    }

    private fun activeCameraInfo(): CameraInfoItem? {
        return cameras.firstOrNull { it.id == activeCameraId } ?: cameras.firstOrNull()
    }

    /**
     * Computes exact clockwise rotation sent to the Windows PC decoder so the video is always
     * upright regardless of whether the user holds the phone vertically or props it horizontally
     * for Google Meet, Zoom, Discord, or OBS.
     */
    private fun recomputeEffectiveRotation(pushCaps: Boolean) {
        val cam = activeCameraInfo()
        val sensor = cam?.sensorOrientation ?: 90
        val isFront = cam?.facing == "front"

        val computed = when (orientationMode) {
            "landscape" -> {
                // Horizontal 16:9 widescreen fill: keep upright whether phone is held left-up or right-up.
                if (sensorBucketDeg == 90) 180 else 0
            }
            "portrait" -> {
                // Vertical 9:16 upright using the active sensor's exact hardware mounting angle.
                ((sensor % 360) + 360) % 360
            }
            "auto" -> {
                if (isFront) {
                    (sensor - sensorBucketDeg + 360) % 360
                } else {
                    (sensor + sensorBucketDeg) % 360
                }
            }
            else -> rotationDeg
        }

        val changed = computed != rotationDeg
        rotationDeg = computed
        if (streamSource == "camera") {
            cameraEncoder?.setRotation(rotationDeg)
            if (changed && pushCaps && connectionState == "streaming") {
                CamSpeakNative.nativeSendCapabilities(currentCapsJson())
            }
        }
    }

    private fun handleLaunchIntent(intent: Intent?) {
        if (intent == null) return
        val usbHost = intent.getStringExtra("usb_host")
        val usbPort = intent.getIntExtra("usb_port", 0)
        val usbPin = intent.getStringExtra("usb_pin")
        val auto = intent.getBooleanExtra("auto_connect", false)

        if (!usbHost.isNullOrBlank()) {
            mode = if (usbHost == "127.0.0.1") "usb" else "wifi"
            if (usbHost != "127.0.0.1") hostIp = usbHost
        }
        if (usbPort in 1024..65535) {
            portText = usbPort.toString()
        }
        if (!usbPin.isNullOrBlank()) {
            pinText = usbPin.trim()
        }
        savePrefs()
        if (auto) {
            userManuallyDisconnected = false
            pendingAutoConnect = true
        }
    }

    private fun savePrefs() {
        val activeFacing = activeCameraInfo()?.facing ?: "back"
        prefs.edit()
            .putString("mode", mode)
            .putString("host_ip", hostIp)
            .putString("port", portText)
            .putString("pin", pinText)
            .putString("orientation_mode", orientationMode)
            .putBoolean("auto_connect", autoConnectEnabled)
            .putBoolean("mirror_video", mirrorVideo)
            .putBoolean("video_paused", videoPaused)
            .putBoolean("audio_muted", audioMuted)
            .putString("camera_facing", activeFacing)
            .putInt("video_width", activeWidth)
            .putInt("video_height", activeHeight)
            .putInt("video_fps", activeFps)
            .putString("pip_corner", pipCorner.key)
            .putString("facecam_facing", facecamFacing)
            .apply()
    }

    private fun checkOrRequestPermissions() {
        val needed = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            needed.add(Manifest.permission.CAMERA)
        }
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            needed.add(Manifest.permission.RECORD_AUDIO)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            needed.add(Manifest.permission.POST_NOTIFICATIONS)
        }

        if (needed.isEmpty()) {
            hasPermissions = true
            initCaptureHardware()
            if (pendingAutoConnect) {
                pendingAutoConnect = false
                startStreamConnection()
            }
        } else {
            permissionLauncher.launch(needed.toTypedArray())
        }
    }

    /**
     * Aligns active resolution, FPS, and bitrate with the selected lens's real hardware options
     * so switching between a 1080p back lens and a 720p/480p front lens never asks Camera2
     * for an unsupported format.
     */
    private fun alignFormatToCamera(cam: CameraInfoItem) {
        if (cam.resolutions.isNotEmpty()) {
            val chosenRes = cam.resolutions.firstOrNull { it.width == activeWidth && it.height == activeHeight }
                ?: cam.resolutions.firstOrNull { it.width == 1280 && it.height == 720 }
                ?: cam.resolutions.first()
            activeWidth = chosenRes.width
            activeHeight = chosenRes.height
        }
        if (cam.fpsOptions.isNotEmpty() && !cam.fpsOptions.contains(activeFps)) {
            activeFps = cam.fpsOptions.firstOrNull { it == 30 } ?: cam.fpsOptions.first()
        }
        activeBitrateKbps = when {
            activeWidth >= 1920 -> 6500
            activeWidth >= 1280 -> 4500
            else -> 2500
        }
    }

    private fun initCaptureHardware() {
        if (cameras.isEmpty()) {
            cameras = CapabilityProbe.probeCameras(this)
            val savedFacing = prefs.getString("camera_facing", "back") ?: "back"
            val chosen = cameras.firstOrNull { it.facing == savedFacing } ?: cameras.firstOrNull()
            if (chosen != null) {
                activeCameraId = chosen.id
                alignFormatToCamera(chosen)
                savePrefs()
                recomputeEffectiveRotation(pushCaps = false)
            } else {
                diagnostic = DiagnosticBanner(
                    code = "CS-CAM-402",
                    title = "No cameras detected",
                    reason = "Android Camera2 returned zero accessible lenses on this device.",
                    suggestion = "Verify Camera permission in Android App Settings, close other camera apps, and tap Retry camera.",
                )
            }
        }

        if (cameraEncoder == null && cameras.isNotEmpty()) {
            cameraEncoder = CameraEncoder(
                context = this,
                onError = { code, title, reason, suggestion ->
                    runOnUiThread {
                        diagnostic = DiagnosticBanner(code, title, reason, suggestion)
                    }
                },
                onQrDetected = { rawUri ->
                    runOnUiThread {
                        handleScannedQr(rawUri)
                    }
                },
            )
            cameraEncoder?.setVideoPaused(videoPaused)
            if (streamSource == "camera") {
                startCameraPipeline()
            }
        }

        if (audioCapturer == null) {
            audioCapturer = AudioCapturer(
                onLevel = { lvl -> audioLevel = lvl },
                onError = { code, title, reason, suggestion ->
                    runOnUiThread {
                        diagnostic = DiagnosticBanner(code, title, reason, suggestion)
                    }
                },
            )
            audioCapturer?.setMuted(audioMuted)
            audioCapturer?.start()
        }
    }

    /**
     * Re-probes Camera2 sensors from scratch and restarts the video pipeline so users can recover
     * from transient HAL locks or newly granted Camera permissions in one tap.
     */
    private fun retryCameraHardware() {
        val camOk = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        val micOk = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        hasPermissions = camOk && micOk
        if (!hasPermissions) {
            checkOrRequestPermissions()
            return
        }
        diagnostic = null
        cameras = CapabilityProbe.probeCameras(this)
        val chosen = cameras.firstOrNull { it.id == activeCameraId }
            ?: cameras.firstOrNull { it.facing == (prefs.getString("camera_facing", "back") ?: "back") }
            ?: cameras.firstOrNull()
        if (chosen == null) {
            diagnostic = DiagnosticBanner(
                code = "CS-CAM-402",
                title = "No cameras detected",
                reason = "Android Camera2 returned zero accessible lenses on this device.",
                suggestion = "Verify Camera permission in Android App Settings and close other apps using the camera.",
            )
            return
        }
        activeCameraId = chosen.id
        alignFormatToCamera(chosen)
        savePrefs()
        recomputeEffectiveRotation(pushCaps = false)

        if (cameraEncoder == null) {
            initCaptureHardware()
        } else if (streamSource == "camera") {
            startCameraPipeline()
            cameraEncoder?.setVideoPaused(videoPaused)
            cameraEncoder?.setStreamingActive(connectionState == "streaming")
        }
        if (connectionState == "streaming") {
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    private fun startCameraPipeline() {
        cameraEncoder?.configureAndStart(
            camId = activeCameraId,
            w = activeWidth,
            h = activeHeight,
            targetFps = activeFps,
            targetBitrateKbps = activeBitrateKbps,
            rotDeg = rotationDeg,
        )
    }

    private fun preferredFacecamInfo(): CameraInfoItem? {
        return cameras.firstOrNull { it.facing == facecamFacing }
            ?: cameras.firstOrNull { it.facing == "front" }
            ?: cameras.firstOrNull()
    }

    /**
     * Switches to Android Screen Share or Screen + Corner Facecam.
     * If screen share is already active, toggles the facecam overlay live without re-prompting
     * Android's MediaProjection consent dialog.
     */
    private fun requestScreenShare(withFacecam: Boolean) {
        if (!hasPermissions) {
            checkOrRequestPermissions()
            return
        }
        val targetSource = if (withFacecam) "screen_pip" else "screen"
        if (streamSource != "camera" && screenShareEncoder?.isRunning() == true) {
            streamSource = targetSource
            screenShareEncoder?.setFacecamEnabled(withFacecam, preferredFacecamInfo())
            return
        }
        pendingScreenSource = targetSource
        val mpm = getSystemService(MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        screenCaptureLauncher.launch(mpm.createScreenCaptureIntent())
    }

    private fun startScreenSharePipeline(projection: MediaProjection, withFacecam: Boolean) {
        screenShareEncoder?.stop()
        val enc = ScreenShareEncoder(
            context = this,
            onProjectionStopped = {
                runOnUiThread {
                    if (streamSource != "camera") {
                        resumeCameraAfterScreenShare()
                    }
                }
            },
            onError = { code, title, reason, suggestion ->
                runOnUiThread {
                    diagnostic = DiagnosticBanner(code, title, reason, suggestion)
                }
            },
        )
        screenShareEncoder = enc
        streamSource = if (withFacecam) "screen_pip" else "screen"
        // Always start screen share upright and un-mirrored (never inherit camera's 90° or mirror state).
        screenRotationDeg = 0
        screenMirror = false
        qrScanning = false
        videoPaused = false
        diagnostic = null
        enc.setVideoPaused(false)
        enc.start(
            projection = projection,
            enableFacecam = withFacecam,
            facecamInfo = preferredFacecamInfo(),
            corner = pipCorner,
            currentlyStreaming = (connectionState == "streaming"),
        )
        if (connectionState == "streaming") {
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    /**
     * Tears down MediaProjection + VirtualDisplay cleanly and restores live Camera2 capture
     * without dropping the active PC stream.
     */
    private fun resumeCameraAfterScreenShare(restartCamera: Boolean = true) {
        screenShareEncoder?.stop()
        screenShareEncoder = null
        streamSource = "camera"
        if (StreamForegroundService.isRunning && connectionState == "streaming") {
            try {
                startService(
                    Intent(this, StreamForegroundService::class.java)
                        .setAction(StreamForegroundService.ACTION_STOP_PROJECTION)
                )
            } catch (_: Exception) {
            }
        } else if (StreamForegroundService.isRunning && connectionState == "disconnected") {
            stopService(Intent(this, StreamForegroundService::class.java))
        }
        if (restartCamera && hasPermissions) {
            recomputeEffectiveRotation(pushCaps = false)
            startCameraPipeline()
            cameraEncoder?.setVideoPaused(videoPaused)
            cameraEncoder?.setStreamingActive(connectionState == "streaming")
        }
        if (connectionState == "streaming") {
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    private fun cyclePipCorner() {
        pipCorner = pipCorner.next()
        savePrefs()
        screenShareEncoder?.setPipCorner(pipCorner)
    }

    private fun toggleFacecamLens() {
        facecamFacing = if (facecamFacing == "front") "back" else "front"
        savePrefs()
        preferredFacecamInfo()?.let { info ->
            screenShareEncoder?.switchFacecamLens(info)
        }
    }

    private fun rotateScreenShare90() {
        screenRotationDeg = (screenRotationDeg + 90) % 360
        screenShareEncoder?.setRotation(screenRotationDeg)
        if (connectionState == "streaming") {
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    private fun currentCapsJson(): String {
        val isScreen = streamSource != "camera"
        val scrW = screenShareEncoder?.outputWidth() ?: 1920
        val scrH = screenShareEncoder?.outputHeight() ?: 1080
        return CapabilityProbe.buildCapabilitiesJson(
            cameras = cameras,
            activeCameraId = activeCameraId,
            width = if (isScreen) scrW else activeWidth,
            height = if (isScreen) scrH else activeHeight,
            fps = if (isScreen) 30 else activeFps,
            bitrateKbps = if (isScreen) 10000 else activeBitrateKbps,
            // Screen share keeps its own independent rotation (default 0°) and mirror (default false)
            // so it never inherits Camera's 90°/mirror state, while still obeying three-dot and PC controls.
            rotationDeg = if (isScreen) screenRotationDeg else rotationDeg,
            orientationMode = if (isScreen) "landscape" else orientationMode,
            mirrorVideo = if (isScreen) screenMirror else mirrorVideo,
            torchOn = if (isScreen) false else torchOn,
            videoPaused = videoPaused,
            audioMuted = audioMuted,
        )
    }

    private fun startStreamConnection(overrideMode: String? = null, overrideHost: String? = null) {
        if (!hasPermissions) {
            checkOrRequestPermissions()
            return
        }
        val cleanPin = pinText.trim()
        if (cleanPin.length != 6 || !cleanPin.all { it.isDigit() }) {
            diagnostic = DiagnosticBanner(
                code = "CS-SEC-201",
                title = "Enter 6-digit pairing PIN",
                reason = "CamSpeak requires the 6-digit PIN displayed on your PC to establish X25519 encryption.",
                suggestion = "Type the 6-digit PIN from CamSpeak PC, scan the QR code, or click Connect USB on the PC.",
            )
            return
        }

        val effectiveMode = overrideMode ?: mode
        val port = portText.trim().toIntOrNull()?.takeIf { it in 1024..65535 } ?: 47820
        val targetHost = if (effectiveMode == "usb") "127.0.0.1" else (overrideHost ?: hostIp.trim())
        if (targetHost.isEmpty()) {
            diagnostic = DiagnosticBanner(
                code = "CS-NET-102",
                title = "PC IP address is empty",
                reason = "Wi-Fi mode needs the PC's local IPv4 address.",
                suggestion = "Tap Find PC, Scan QR, or switch to USB mode.",
            )
            return
        }

        userManuallyDisconnected = false
        mode = effectiveMode
        if (effectiveMode == "wifi" && targetHost != "127.0.0.1") {
            hostIp = targetHost
        }
        diagnostic = null
        savePrefs()
        qrScanning = false
        cameraEncoder?.setQrScanEnabled(false)

        val fgs = Intent(this, StreamForegroundService::class.java)
            .putExtra(StreamForegroundService.EXTRA_STATUS, "Streaming to $targetHost:$port ($effectiveMode)")
            .putExtra(StreamForegroundService.EXTRA_INCLUDE_CAMERA, streamSource != "screen")
        try {
            if (StreamForegroundService.isRunning) {
                startService(fgs)
            } else {
                ContextCompat.startForegroundService(this, fgs)
            }
        } catch (_: Exception) {
            // Do not crash streaming if OEM power manager temporarily blocks background FGS start.
        }

        val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
        CamSpeakNative.nativeConnect(
            host = targetHost,
            port = port,
            pin = cleanPin,
            transport = effectiveMode,
            deviceName = deviceName,
            model = Build.MODEL ?: "Android",
            capsJson = currentCapsJson(),
        )
    }

    private fun stopStreamConnection(reason: String, manual: Boolean, stopFgs: Boolean = true) {
        if (manual) {
            userManuallyDisconnected = true
        }
        CamSpeakNative.nativeDisconnect(reason)
        cameraEncoder?.setStreamingActive(false)
        screenShareEncoder?.setStreamingActive(false)
        connectionState = "disconnected"
        connectedHostName = ""
        activeTransport = ""
        rttMs = 0
        bitrateKbps = 0
        if (manual && streamSource != "camera") {
            // Stop MediaProjection + VirtualDisplay when user explicitly disconnects or hits notification Stop.
            screenShareEncoder?.stop()
            screenShareEncoder = null
            streamSource = "camera"
            if (hasPermissions) {
                recomputeEffectiveRotation(pushCaps = false)
                startCameraPipeline()
                cameraEncoder?.setVideoPaused(videoPaused)
            }
        }
        if (stopFgs && StreamForegroundService.isRunning) {
            stopService(Intent(this, StreamForegroundService::class.java))
        }
    }

    /**
     * Cleanly terminates any active session, refreshes active video pipeline and AudioRecord,
     * and establishes a fresh X25519 encrypted stream so any hiccup clears in one tap.
     */
    private fun reconnectStream() {
        stopStreamConnection("Refreshing connection", manual = false, stopFgs = false)
        diagnostic = null
        if (streamSource == "camera") {
            startCameraPipeline()
        }
        audioCapturer?.stop()
        audioCapturer?.start()
        startStreamConnection()
    }

    private fun handleScannedQr(raw: String) {
        if (!raw.startsWith("camspeak://pair")) return
        val uri = Uri.parse(raw)
        val qrHost = uri.getQueryParameter("host")
        val qrPort = uri.getQueryParameter("port")
        val qrPin = uri.getQueryParameter("pin")
        if (!qrHost.isNullOrBlank() && !qrPin.isNullOrBlank()) {
            mode = "wifi"
            hostIp = qrHost
            if (!qrPort.isNullOrBlank()) portText = qrPort
            pinText = qrPin
            qrScanning = false
            cameraEncoder?.setQrScanEnabled(false)
            savePrefs()
            startStreamConnection(overrideMode = "wifi", overrideHost = qrHost)
        }
    }

    private fun handleNativeEventJson(rawJson: String) {
        try {
            val obj = JSONObject(rawJson)
            when (obj.optString("type")) {
                "state" -> {
                    val st = obj.optString("state", "disconnected")
                    connectionState = st
                    connectedHostName = obj.optString("host_name", "")
                    activeTransport = obj.optString("transport", "")
                    val isLive = st == "streaming"
                    if (streamSource != "camera") {
                        cameraEncoder?.setStreamingActive(false)
                        screenShareEncoder?.setStreamingActive(isLive)
                    } else {
                        screenShareEncoder?.setStreamingActive(false)
                        cameraEncoder?.setStreamingActive(isLive)
                    }
                    if (!isLive && st == "disconnected" && StreamForegroundService.isRunning && streamSource == "camera") {
                        stopService(Intent(this, StreamForegroundService::class.java))
                    }
                }
                "stats" -> {
                    rttMs = obj.optInt("rtt_ms", 0)
                    bitrateKbps = obj.optInt("bitrate_kbps", 0)
                    framesSent = obj.optLong("frames_sent", 0L)
                }
                "error" -> {
                    val err = obj.optJSONObject("error")
                    if (err != null) {
                        val code = err.optString("code", "CS-ERR")
                        // Stop auto-connect loop if PIN itself was rejected so we don't trigger rate-limit lockout.
                        if (code == "CS-SEC-201" || code == "CS-SEC-204") {
                            userManuallyDisconnected = true
                        }
                        diagnostic = DiagnosticBanner(
                            code = code,
                            title = err.optString("title", "Connection error"),
                            reason = err.optString("reason", "Unknown failure"),
                            suggestion = err.optString("suggestion", "Check connection and retry."),
                        )
                    }
                }
                "control" -> {
                    val cmd = obj.optJSONObject("command") ?: return
                    applyRemoteControl(cmd)
                }
            }
        } catch (_: Exception) {
        }
    }

    private fun applyRemoteControl(cmd: JSONObject) {
        when (cmd.optString("cmd")) {
            "switch_camera" -> {
                val targetId = cmd.optString("camera_id")
                val found = cameras.firstOrNull { it.id == targetId }
                if (found != null) {
                    if (streamSource == "screen_pip") {
                        facecamFacing = found.facing
                        savePrefs()
                        screenShareEncoder?.switchFacecamLens(found)
                        CamSpeakNative.nativeSendControlAck(true, "Switched facecam", currentCapsJson())
                    } else if (streamSource == "camera") {
                        activeCameraId = found.id
                        torchOn = false
                        alignFormatToCamera(found)
                        savePrefs()
                        recomputeEffectiveRotation(pushCaps = false)
                        startCameraPipeline()
                        cameraEncoder?.setStreamingActive(connectionState == "streaming")
                        CamSpeakNative.nativeSendControlAck(true, "Switched camera", currentCapsJson())
                    }
                }
            }
            "set_video_format" -> {
                val reqW = cmd.optInt("width", activeWidth)
                val reqH = cmd.optInt("height", activeHeight)
                val reqFps = cmd.optInt("fps", activeFps)
                val cam = activeCameraInfo()
                if (cam != null && cam.resolutions.isNotEmpty()) {
                    val matched = cam.resolutions.firstOrNull { it.width == reqW && it.height == reqH }
                        ?: cam.resolutions.minByOrNull { kotlin.math.abs(it.width - reqW) + kotlin.math.abs(it.height - reqH) }
                        ?: cam.resolutions.first()
                    activeWidth = matched.width
                    activeHeight = matched.height
                } else {
                    activeWidth = reqW
                    activeHeight = reqH
                }
                activeFps = if (cam != null && cam.fpsOptions.isNotEmpty() && !cam.fpsOptions.contains(reqFps)) {
                    cam.fpsOptions.firstOrNull { it == 30 } ?: cam.fpsOptions.first()
                } else {
                    reqFps
                }
                activeBitrateKbps = cmd.optInt(
                    "bitrate_kbps",
                    when {
                        activeWidth >= 1920 -> 6500
                        activeWidth >= 1280 -> 4500
                        else -> 2500
                    },
                )
                savePrefs()
                if (streamSource == "camera") {
                    startCameraPipeline()
                    cameraEncoder?.setStreamingActive(connectionState == "streaming")
                }
                CamSpeakNative.nativeSendControlAck(true, "Updated video format", currentCapsJson())
            }
            "set_orientation_mode" -> {
                orientationMode = cmd.optString("mode", "auto")
                savePrefs()
                if (streamSource == "camera") {
                    recomputeEffectiveRotation(pushCaps = false)
                }
                CamSpeakNative.nativeSendControlAck(true, "Updated orientation", currentCapsJson())
            }
            "set_rotation" -> {
                val deg = ((cmd.optInt("degrees", 0) / 90) * 90).mod(360)
                if (streamSource != "camera") {
                    screenRotationDeg = deg
                    screenShareEncoder?.setRotation(screenRotationDeg)
                } else {
                    orientationMode = "manual"
                    rotationDeg = deg
                    cameraEncoder?.setRotation(rotationDeg)
                    savePrefs()
                }
                CamSpeakNative.nativeSendControlAck(true, "Updated rotation", currentCapsJson())
            }
            "set_mirror_video" -> {
                val enabled = cmd.optBoolean("enabled", false)
                if (streamSource != "camera") {
                    screenMirror = enabled
                } else {
                    mirrorVideo = enabled
                    savePrefs()
                }
                CamSpeakNative.nativeSendControlAck(true, "Updated mirror", currentCapsJson())
            }
            "set_torch" -> {
                torchOn = cmd.optBoolean("enabled", false)
                if (streamSource == "camera") {
                    cameraEncoder?.setTorch(torchOn)
                }
                CamSpeakNative.nativeSendControlAck(true, "Updated torch", currentCapsJson())
            }
            "trigger_autofocus" -> {
                if (streamSource == "camera") {
                    cameraEncoder?.triggerAutofocus()
                }
                CamSpeakNative.nativeSendControlAck(true, "Autofocus triggered", currentCapsJson())
            }
            "set_video_paused" -> {
                videoPaused = cmd.optBoolean("paused", false)
                if (streamSource != "camera") {
                    screenShareEncoder?.setVideoPaused(videoPaused)
                } else {
                    cameraEncoder?.setVideoPaused(videoPaused)
                }
                savePrefs()
                CamSpeakNative.nativeSendControlAck(true, "Updated video state", currentCapsJson())
            }
            "set_audio_muted" -> {
                audioMuted = cmd.optBoolean("muted", false)
                audioCapturer?.setMuted(audioMuted)
                savePrefs()
                CamSpeakNative.nativeSendControlAck(true, "Updated mic mute", currentCapsJson())
            }
            "request_keyframe" -> {
                if (streamSource != "camera") {
                    screenShareEncoder?.requestKeyframe()
                } else {
                    cameraEncoder?.requestKeyframe()
                }
            }
            "query_capabilities" -> {
                CamSpeakNative.nativeSendCapabilities(currentCapsJson())
            }
            "reconnect" -> {
                reconnectStream()
            }
        }
    }

    /**
     * Switches directly between the primary Back camera and primary Front camera on every tap
     * so users never land on an auxiliary depth, macro, or monochrome sensor.
     */
    private fun switchFrontBackCamera() {
        val current = activeCameraInfo() ?: return
        val primaryBack = cameras.firstOrNull { it.facing == "back" }
        val primaryFront = cameras.firstOrNull { it.facing == "front" }
        val target = if (current.facing == "front") {
            primaryBack ?: cameras.firstOrNull { it.id != current.id }
        } else {
            primaryFront ?: cameras.firstOrNull { it.id != current.id }
        } ?: return

        activeCameraId = target.id
        torchOn = false
        alignFormatToCamera(target)
        savePrefs()
        recomputeEffectiveRotation(pushCaps = false)
        startCameraPipeline()
        if (connectionState == "streaming") {
            cameraEncoder?.setStreamingActive(true)
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    private fun cycleOrientationMode() {
        orientationMode = when (orientationMode) {
            "auto" -> "landscape"
            "landscape" -> "portrait"
            else -> "auto"
        }
        savePrefs()
        recomputeEffectiveRotation(pushCaps = true)
    }

    private fun cycleResolution() {
        val cam = activeCameraInfo() ?: return
        val list = cam.resolutions
        if (list.size < 2) return
        val curIdx = list.indexOfFirst { it.width == activeWidth && it.height == activeHeight }.coerceAtLeast(0)
        val next = list[(curIdx + 1) % list.size]
        activeWidth = next.width
        activeHeight = next.height
        activeBitrateKbps = if (activeWidth >= 1920) 6500 else 4500
        savePrefs()
        startCameraPipeline()
        if (connectionState == "streaming") {
            cameraEncoder?.setStreamingActive(true)
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    /**
     * Restores camera, orientation, mirror, audio, and auto-connect settings back to clean defaults
     * while preserving saved PIN and PC address so the user stays paired without re-scanning QR.
     */
    private fun resetSettingsToDefaults() {
        if (streamSource != "camera") {
            resumeCameraAfterScreenShare(restartCamera = false)
        }
        pipCorner = PipCorner.BOTTOM_RIGHT
        facecamFacing = "front"
        orientationMode = "auto"
        mirrorVideo = true
        autoConnectEnabled = true
        userManuallyDisconnected = false
        torchOn = false
        videoPaused = false
        audioMuted = false
        diagnostic = null

        val primaryBack = cameras.firstOrNull { it.facing == "back" } ?: cameras.firstOrNull()
        if (primaryBack != null) {
            activeCameraId = primaryBack.id
            val pref = primaryBack.resolutions.firstOrNull { it.width == 1280 && it.height == 720 }
                ?: primaryBack.resolutions.first()
            activeWidth = pref.width
            activeHeight = pref.height
        }
        activeFps = 30
        activeBitrateKbps = 4500
        savePrefs()

        recomputeEffectiveRotation(pushCaps = false)
        cameraEncoder?.setTorch(false)
        cameraEncoder?.setVideoPaused(false)
        audioCapturer?.setMuted(false)
        startCameraPipeline()
        if (connectionState == "streaming") {
            cameraEncoder?.setStreamingActive(true)
            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
        }
    }

    @Composable
    private fun CamSpeakPhoneScreen() {
        val scope = rememberCoroutineScope()
        val colors = MaterialTheme.colorScheme
        val scroll = rememberScrollState()
        var overflowOpen by remember { mutableStateOf(false) }

        // Poll structured Rust JNI events and notification stop state smoothly on main UI loop.
        LaunchedEffect(Unit) {
            while (true) {
                if (StreamForegroundService.stoppedFromNotificationSeq != lastHandledNotifStopSeq) {
                    syncStoppedFromNotification()
                }
                while (true) {
                    val ev = CamSpeakNative.nativePollEvent() ?: break
                    handleNativeEventJson(ev)
                }
                // Defensive reconciliation: if native transport is closed while UI still shows streaming,
                // snap the button back from Disconnect to Start stream immediately.
                if (connectionState == "streaming" && !CamSpeakNative.nativeIsConnected()) {
                    cameraEncoder?.setStreamingActive(false)
                    screenShareEncoder?.setStreamingActive(false)
                    connectionState = "disconnected"
                    connectedHostName = ""
                    activeTransport = ""
                    rttMs = 0
                    bitrateKbps = 0
                }
                delay(80)
            }
        }

        // Seamless zero-friction Auto-Connect loop:
        // Whenever opened (after first pairing), probes USB tunnel first then Wi-Fi LAN so opening
        // Google Meet + opening CamSpeak on Android connects automatically in under a second.
        LaunchedEffect(hasPermissions, autoConnectEnabled, userManuallyDisconnected, pinText) {
            if (!hasPermissions || !autoConnectEnabled || userManuallyDisconnected) return@LaunchedEffect
            if (pinText.trim().length != 6) return@LaunchedEffect

            delay(550)
            while (autoConnectEnabled && !userManuallyDisconnected) {
                if (connectionState == "disconnected" && !qrScanning) {
                    val port = portText.trim().toIntOrNull()?.takeIf { it in 1024..65535 } ?: 47820

                    // 1. Prefer USB ADB tunnel only when a USB cable is actually plugged in,
                    // avoiding stale localhost sockets when the user unplugged for Wi-Fi mode.
                    val usbPlugged = try {
                        val bIntent = registerReceiver(null, android.content.IntentFilter(Intent.ACTION_BATTERY_CHANGED))
                        val plugged = bIntent?.getIntExtra(android.os.BatteryManager.EXTRA_PLUGGED, 0) ?: 0
                        (plugged and android.os.BatteryManager.BATTERY_PLUGGED_USB) != 0
                    } catch (_: Exception) {
                        false
                    }
                    val usbReady = if (usbPlugged) {
                        withContext(Dispatchers.IO) {
                            CamSpeakNative.nativeProbeTcp("127.0.0.1", port, 180)
                        }
                    } else false
                    if (usbReady && connectionState == "disconnected" && !userManuallyDisconnected) {
                        startStreamConnection(overrideMode = "usb", overrideHost = "127.0.0.1")
                        delay(3500)
                        continue
                    }

                    // 2. Otherwise probe last known Wi-Fi PC IP cleanly.
                    val savedIp = hostIp.trim()
                    val wifiDirect = if (savedIp.isNotEmpty() && savedIp != "127.0.0.1") {
                        withContext(Dispatchers.IO) {
                            CamSpeakNative.nativeProbeTcp(savedIp, port, 320)
                        }
                    } else false

                    if (wifiDirect && connectionState == "disconnected" && !userManuallyDisconnected) {
                        startStreamConnection(overrideMode = "wifi", overrideHost = savedIp)
                        delay(3500)
                        continue
                    }

                    // 3. Fallback: auto-discover PC over UDP LAN broadcast if DHCP IP changed.
                    val discJson = withContext(Dispatchers.IO) {
                        CamSpeakNative.nativeDiscoverLanPc(650)
                    }
                    try {
                        val arr = JSONArray(discJson)
                        if (arr.length() > 0 && connectionState == "disconnected" && !userManuallyDisconnected) {
                            val first = arr.getJSONObject(0)
                            val foundIp = first.optString("ip", "")
                            val foundPort = first.optInt("port", port)
                            if (foundIp.isNotBlank()) {
                                portText = foundPort.toString()
                                startStreamConnection(overrideMode = "wifi", overrideHost = foundIp)
                                delay(3500)
                                continue
                            }
                        }
                    } catch (_: Exception) {
                    }
                }
                delay(2200)
            }
        }

        Scaffold(
            containerColor = colors.background,
            topBar = {
                Surface(
                    color = colors.surface,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .statusBarsPadding()
                                .padding(horizontal = 16.dp, vertical = 12.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                CamSpeakMarkIcon(modifier = Modifier.size(28.dp))
                                Text(
                                    text = "CamSpeak",
                                    style = MaterialTheme.typography.titleMedium,
                                    color = colors.onSurface,
                                )
                            }

                            val isLive = connectionState == "streaming"
                            val statusDotColor = when (connectionState) {
                                "streaming" -> colors.primary
                                "connecting" -> CamSpeakPalette.WarnDark
                                else -> colors.onSurfaceVariant
                            }
                            Row(
                                modifier = Modifier
                                    .clip(RoundedCornerShape(6.dp))
                                    .background(colors.surfaceVariant)
                                    .border(
                                        1.dp,
                                        if (isLive) colors.primary else colors.outline,
                                        RoundedCornerShape(6.dp),
                                    )
                                    .padding(horizontal = 8.dp, vertical = 4.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Box(
                                    modifier = Modifier
                                        .size(7.dp)
                                        .clip(CircleShape)
                                        .background(statusDotColor)
                                )
                                Text(
                                    text = when (connectionState) {
                                        "streaming" -> "${activeTransport.uppercase()} · E2EE"
                                        "connecting" -> "Pairing..."
                                        else -> if (autoConnectEnabled && pinText.length == 6) "Auto-ready" else "Ready"
                                    },
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.onSurface,
                                )
                            }
                        }
                        HorizontalDivider(color = colors.outline, thickness = 1.dp)
                    }
                }
            },
        ) { innerPad ->
            val isPortraitOutput = (rotationDeg == 90 || rotationDeg == 270)
            // Keep the live TextureView instance alive across 9:16 <-> 16:9 transitions with zero Camera2 blink.
            val cameraTextureView = remember {
                movableContentOf {
                    val transformKey = Triple(sensorBucketDeg, rotationDeg, activeWidth)
                    AndroidView(
                        modifier = Modifier.fillMaxSize(),
                        factory = { ctx ->
                            TextureView(ctx).apply {
                                val textureView = this
                                addOnLayoutChangeListener { v, _, _, _, _, _, _, _, _ ->
                                    if (v.width > 0 && v.height > 0) {
                                        updatePreviewTransform(textureView, v.width, v.height)
                                    }
                                }
                                surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                                    override fun onSurfaceTextureAvailable(st: SurfaceTexture, w: Int, h: Int) {
                                        cameraEncoder?.setPreviewTexture(st)
                                        updatePreviewTransform(textureView, w, h)
                                    }
                                    override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, w: Int, h: Int) {
                                        updatePreviewTransform(textureView, w, h)
                                    }
                                    override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean {
                                        cameraEncoder?.setPreviewTexture(null)
                                        return true
                                    }
                                    override fun onSurfaceTextureUpdated(st: SurfaceTexture) {}
                                }
                            }
                        },
                        update = { tv ->
                            @Suppress("UNUSED_EXPRESSION")
                            transformKey
                            if (tv.width > 0 && tv.height > 0) {
                                updatePreviewTransform(tv, tv.width, tv.height)
                            }
                        },
                    )
                }
            }

            @Composable
            fun OverflowMenuButton() {
                Box {
                    Box(
                        modifier = Modifier
                            .size(width = 38.dp, height = 34.dp)
                            .clip(RoundedCornerShape(6.dp))
                            .background(if (overflowOpen) colors.surfaceVariant else Color.Transparent)
                            .border(1.dp, colors.outline, RoundedCornerShape(6.dp))
                            .clickable { overflowOpen = true },
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "\u22EE",
                            fontSize = 18.sp,
                            fontWeight = FontWeight.Bold,
                            color = colors.onSurface,
                        )
                    }

                    DropdownMenu(
                        expanded = overflowOpen,
                        onDismissRequest = { overflowOpen = false },
                        containerColor = colors.surface,
                    ) {
                        val isScreen = streamSource != "camera"
                        if (!isScreen) {
                            val orientLabel = when (orientationMode) {
                                "landscape" -> "Horizontal"
                                "portrait" -> "Vertical"
                                "auto" -> "Auto"
                                else -> "Custom ${rotationDeg}°"
                            }
                            DropdownMenuItem(
                                text = { Text("Orientation: $orientLabel") },
                                onClick = { cycleOrientationMode() },
                            )
                        }
                        val shownRot = if (isScreen) screenRotationDeg else rotationDeg
                        DropdownMenuItem(
                            text = { Text("Rotate picture 90° (${shownRot}°)") },
                            onClick = {
                                if (isScreen) {
                                    rotateScreenShare90()
                                } else {
                                    orientationMode = "manual"
                                    rotationDeg = (rotationDeg + 90) % 360
                                    cameraEncoder?.setRotation(rotationDeg)
                                    savePrefs()
                                    if (connectionState == "streaming") {
                                        CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                    }
                                }
                            },
                        )
                        val shownMirror = if (isScreen) screenMirror else mirrorVideo
                        DropdownMenuItem(
                            text = { Text("Mirror image: ${if (shownMirror) "On" else "Off"}") },
                            onClick = {
                                if (isScreen) {
                                    screenMirror = !screenMirror
                                } else {
                                    mirrorVideo = !mirrorVideo
                                    savePrefs()
                                }
                                if (connectionState == "streaming") {
                                    CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                }
                            },
                        )
                        if (!isScreen && activeCameraInfo()?.hasFlash == true) {
                            DropdownMenuItem(
                                text = { Text("Flashlight: ${if (torchOn) "On" else "Off"}") },
                                onClick = {
                                    torchOn = !torchOn
                                    cameraEncoder?.setTorch(torchOn)
                                    if (connectionState == "streaming") {
                                        CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                    }
                                },
                            )
                        }
                        if (!isScreen) {
                            val qualityTag = "${minOf(activeWidth, activeHeight)}p"
                            DropdownMenuItem(
                                text = { Text("Video quality: $qualityTag (${activeFps} fps)") },
                                onClick = { cycleResolution() },
                            )
                        }
                        DropdownMenuItem(
                            text = { Text("Auto-connect: ${if (autoConnectEnabled) "On" else "Off"}") },
                            onClick = {
                                autoConnectEnabled = !autoConnectEnabled
                                if (autoConnectEnabled) userManuallyDisconnected = false
                                savePrefs()
                            },
                        )
                        HorizontalDivider(color = colors.outline)
                        DropdownMenuItem(
                            text = { Text("Reconnect") },
                            onClick = {
                                overflowOpen = false
                                reconnectStream()
                            },
                        )
                        DropdownMenuItem(
                            text = { Text("Reset to defaults") },
                            onClick = {
                                overflowOpen = false
                                resetSettingsToDefaults()
                            },
                        )
                        DropdownMenuItem(
                            text = {
                                Text(
                                    if (checkingUpdates) "Checking Cloudflare..."
                                    else "Check for updates (v${BuildConfig.VERSION_NAME})"
                                )
                            },
                            onClick = {
                                overflowOpen = false
                                checkingUpdates = true
                                updateStatusNote = "Checking Cloudflare for updates..."
                                scope.launch {
                                    val res = withContext(Dispatchers.IO) {
                                        UpdateManager.checkForUpdate()
                                    }
                                    checkingUpdates = false
                                    res.onSuccess { info ->
                                        updateInfo = info
                                        updateStatusNote = if (info.updateAvailable) {
                                            "Update v${info.latestVersion} available:\n${info.notes}"
                                        } else {
                                            "Up to date on CamSpeak v${info.currentVersion}."
                                        }
                                    }.onFailure { err ->
                                        updateStatusNote = null
                                        diagnostic = DiagnosticBanner(
                                            code = "CS-UPD-901",
                                            title = "Could not check for updates",
                                            reason = err.message ?: "Network error",
                                            suggestion = "Verify internet access and try again.",
                                        )
                                    }
                                }
                            },
                        )
                    }
                }
            }

            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(innerPad)
                    .navigationBarsPadding()
                    .verticalScroll(scroll)
                    .padding(horizontal = 16.dp, vertical = 10.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                if (!hasPermissions) {
                    Surface(
                        color = colors.surface,
                        shape = RoundedCornerShape(8.dp),
                        border = BorderStroke(1.dp, colors.outline),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(16.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text(
                                "Permissions needed",
                                style = MaterialTheme.typography.titleSmall,
                                color = colors.onSurface,
                            )
                            Text(
                                "CamSpeak needs Camera and Microphone access to stream your phone directly to Windows.",
                                style = MaterialTheme.typography.bodySmall,
                                color = colors.onSurfaceVariant,
                            )
                            Button(
                                onClick = { checkOrRequestPermissions() },
                                shape = RoundedCornerShape(6.dp),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text("Grant camera and mic access")
                            }
                        }
                    }
                }

                // Actionable Error / Diagnostic Banner pinned at the top so camera, encoder,
                // or screen-share errors are immediately visible without scrolling.
                diagnostic?.let { err ->
                    Surface(
                        color = colors.surface,
                        shape = RoundedCornerShape(8.dp),
                        border = BorderStroke(1.dp, colors.error),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(12.dp),
                            verticalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = err.title,
                                    style = MaterialTheme.typography.titleSmall,
                                    color = colors.error,
                                    modifier = Modifier.weight(1f),
                                )
                                Text(
                                    text = err.code,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.onSurfaceVariant,
                                )
                            }
                            Text(
                                text = err.reason,
                                style = MaterialTheme.typography.bodySmall,
                                color = colors.onSurface,
                            )
                            Text(
                                text = "Fix: ${err.suggestion}",
                                style = MaterialTheme.typography.bodySmall,
                                fontWeight = FontWeight.Medium,
                                color = colors.onSurfaceVariant,
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                CompactControlButton(
                                    label = "Retry camera",
                                    active = false,
                                    modifier = Modifier.weight(1f),
                                    onClick = { retryCameraHardware() },
                                )
                                CompactControlButton(
                                    label = "Dismiss",
                                    active = false,
                                    modifier = Modifier.weight(0.7f),
                                    onClick = { diagnostic = null },
                                )
                            }
                        }
                    }
                }

                if (streamSource == "camera" && isPortraitOutput) {
                    // Vertical 9:16 hold: place exact uncropped 9:16 camera on the left (155x276 dp)
                    // beside the Controls card on the right so there are zero black side bars, zero
                    // zoom crop, zero badge overlap, and all settings + Start stream fit on one screen.
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(276.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .width(155.dp)
                                .fillMaxHeight()
                                .clip(RoundedCornerShape(8.dp))
                                .background(Color(0xFF101418))
                                .border(1.dp, colors.outline, RoundedCornerShape(8.dp))
                                .clickable { if (!videoPaused) cameraEncoder?.triggerAutofocus() },
                            contentAlignment = Alignment.Center,
                        ) {
                            if (hasPermissions) {
                                cameraTextureView()
                            }

                            Box(
                                modifier = Modifier
                                    .align(Alignment.TopStart)
                                    .padding(6.dp),
                            ) {
                                OverlayChip(
                                    text = if (qrScanning) "Scan QR" else "${minOf(activeWidth, activeHeight)}p · ${rotationDeg}°"
                                )
                            }

                            if (connectionState == "streaming") {
                                Box(
                                    modifier = Modifier
                                        .align(Alignment.BottomStart)
                                        .padding(6.dp),
                                ) {
                                    OverlayChip(text = "${bitrateKbps}k · ${rttMs}ms")
                                }
                            }

                            if (videoPaused) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .background(Color(0xFF101418))
                                        .padding(10.dp),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Text(
                                        text = "Camera off\nHardware released",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = Color(0xFFFDE68A),
                                    )
                                }
                            }

                            if (qrScanning) {
                                Box(
                                    modifier = Modifier
                                        .size(116.dp)
                                        .align(Alignment.Center)
                                        .border(2.dp, CamSpeakPalette.AccentDark, RoundedCornerShape(8.dp)),
                                )
                            }
                        }

                        // Compact right-hand Controls card matching exact 276dp height
                        Surface(
                            color = colors.surface,
                            shape = RoundedCornerShape(8.dp),
                            border = BorderStroke(1.dp, colors.outline),
                            modifier = Modifier
                                .weight(1f)
                                .fillMaxHeight(),
                        ) {
                            Column(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .padding(10.dp),
                                verticalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Column(verticalArrangement = Arrangement.spacedBy(5.dp)) {
                                    Text(
                                        text = if (audioMuted) "Mic muted" else "Mic level",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = if (audioMuted) colors.error else colors.onSurfaceVariant,
                                    )
                                    AudioVuBar(
                                        level = if (audioMuted) 0f else audioLevel,
                                        accent = colors.primary,
                                        track = colors.surfaceVariant,
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .height(10.dp),
                                    )
                                }

                                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                    Text(
                                        text = "Source",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = colors.onSurfaceVariant,
                                    )
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                                    ) {
                                        CompactControlButton(
                                            label = "Camera",
                                            active = true,
                                            modifier = Modifier.weight(1f),
                                            onClick = {},
                                        )
                                        CompactControlButton(
                                            label = "Screen",
                                            active = false,
                                            modifier = Modifier.weight(1f),
                                            onClick = { requestScreenShare(withFacecam = false) },
                                        )
                                    }
                                    CompactControlButton(
                                        label = "Screen + Face",
                                        active = false,
                                        modifier = Modifier.fillMaxWidth(),
                                        onClick = { requestScreenShare(withFacecam = true) },
                                    )
                                }

                                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        CompactControlButton(
                                            label = "Switch cam",
                                            active = false,
                                            modifier = Modifier.weight(1f),
                                            onClick = { switchFrontBackCamera() },
                                        )
                                        OverflowMenuButton()
                                    }
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                                    ) {
                                        CompactControlButton(
                                            label = if (videoPaused) "Cam: Off" else "Cam: On",
                                            active = videoPaused,
                                            modifier = Modifier.weight(1f),
                                            onClick = {
                                                videoPaused = !videoPaused
                                                cameraEncoder?.setVideoPaused(videoPaused)
                                                savePrefs()
                                                if (connectionState == "streaming") {
                                                    CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                                }
                                            },
                                        )
                                        CompactControlButton(
                                            label = if (audioMuted) "Mic: Off" else "Mic: On",
                                            active = audioMuted,
                                            danger = audioMuted,
                                            modifier = Modifier.weight(1f),
                                            onClick = {
                                                audioMuted = !audioMuted
                                                audioCapturer?.setMuted(audioMuted)
                                                savePrefs()
                                                if (connectionState == "streaming") {
                                                    CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                                }
                                            },
                                        )
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Horizontal 16:9 camera hold OR active Screen Share / Screen + Facecam
                    if (streamSource != "camera") {
                        ScreenShareStatusCard(
                            withFacecam = streamSource == "screen_pip",
                            pipCorner = pipCorner,
                            facecamFacing = facecamFacing,
                            screenRotationDeg = screenRotationDeg,
                            isStreaming = connectionState == "streaming",
                            videoPaused = videoPaused,
                            bitrateKbps = bitrateKbps,
                            rttMs = rttMs,
                            onToggleFacecam = {
                                requestScreenShare(withFacecam = (streamSource != "screen_pip"))
                            },
                            onCycleCorner = { cyclePipCorner() },
                            onFlipLens = { toggleFacecamLens() },
                            onRotateScreen = { rotateScreenShare90() },
                            onStopScreenShare = { resumeCameraAfterScreenShare() },
                        )
                    } else {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .aspectRatio(16f / 9f)
                                .clip(RoundedCornerShape(8.dp))
                                .background(Color(0xFF101418))
                                .border(1.dp, colors.outline, RoundedCornerShape(8.dp))
                                .clickable { if (!videoPaused) cameraEncoder?.triggerAutofocus() },
                            contentAlignment = Alignment.Center,
                        ) {
                            if (hasPermissions) {
                                cameraTextureView()
                            }

                            Row(
                                modifier = Modifier
                                    .align(Alignment.TopStart)
                                    .padding(10.dp),
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                val orientTag = when (orientationMode) {
                                    "landscape" -> "16:9"
                                    "portrait" -> "9:16"
                                    "auto" -> "Auto ${rotationDeg}°"
                                    else -> "${rotationDeg}°"
                                }
                                OverlayChip(
                                    text = if (qrScanning) "Point at PC QR code" else "${activeWidth}x${activeHeight} · $orientTag"
                                )
                                if (connectionState == "streaming") {
                                    OverlayChip(text = "$bitrateKbps kbps · ${rttMs}ms")
                                }
                            }

                            if (videoPaused) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .background(Color(0xFF101418)),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Text(
                                        text = "Camera off · Hardware released",
                                        style = MaterialTheme.typography.labelMedium,
                                        color = Color(0xFFFDE68A),
                                    )
                                }
                            }

                            if (qrScanning) {
                                Box(
                                    modifier = Modifier
                                        .size(148.dp)
                                        .align(Alignment.Center)
                                        .border(2.dp, CamSpeakPalette.AccentDark, RoundedCornerShape(8.dp)),
                                )
                            }
                        }
                    }

                    // Full-width Audio VU meter + Source Switcher + Primary Strip + Three-Dot Overflow Menu
                    Surface(
                        color = colors.surface,
                        shape = RoundedCornerShape(8.dp),
                        border = BorderStroke(1.dp, colors.outline),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(12.dp),
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Text(
                                    text = if (audioMuted) "Mic muted" else "Mic level",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = if (audioMuted) colors.error else colors.onSurfaceVariant,
                                )
                                AudioVuBar(
                                    level = if (audioMuted) 0f else audioLevel,
                                    accent = colors.primary,
                                    track = colors.surfaceVariant,
                                    modifier = Modifier
                                        .weight(1f)
                                        .height(10.dp),
                                )
                            }

                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = "Source",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.onSurfaceVariant,
                                )
                                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                    ModeTab(
                                        label = "Camera",
                                        selected = streamSource == "camera",
                                        onClick = {
                                            if (streamSource != "camera") {
                                                resumeCameraAfterScreenShare()
                                            }
                                        },
                                    )
                                    ModeTab(
                                        label = "Screen",
                                        selected = streamSource == "screen",
                                        onClick = { requestScreenShare(withFacecam = false) },
                                    )
                                    ModeTab(
                                        label = "Screen + Face",
                                        selected = streamSource == "screen_pip",
                                        onClick = { requestScreenShare(withFacecam = true) },
                                    )
                                }
                            }

                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                CompactControlButton(
                                    label = when (streamSource) {
                                        "screen_pip" -> "Flip face"
                                        "screen" -> "Add face"
                                        else -> "Switch cam"
                                    },
                                    active = false,
                                    modifier = Modifier.weight(1f),
                                    onClick = {
                                        when (streamSource) {
                                            "screen_pip" -> toggleFacecamLens()
                                            "screen" -> requestScreenShare(withFacecam = true)
                                            else -> switchFrontBackCamera()
                                        }
                                    },
                                )
                                CompactControlButton(
                                    label = if (streamSource != "camera") {
                                        if (videoPaused) "Share: Off" else "Share: On"
                                    } else {
                                        if (videoPaused) "Cam: Off" else "Cam: On"
                                    },
                                    active = videoPaused,
                                    modifier = Modifier.weight(1f),
                                    onClick = {
                                        videoPaused = !videoPaused
                                        if (streamSource != "camera") {
                                            screenShareEncoder?.setVideoPaused(videoPaused)
                                        } else {
                                            cameraEncoder?.setVideoPaused(videoPaused)
                                        }
                                        savePrefs()
                                        if (connectionState == "streaming") {
                                            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                        }
                                    },
                                )
                                CompactControlButton(
                                    label = if (audioMuted) "Mic: Off" else "Mic: On",
                                    active = audioMuted,
                                    danger = audioMuted,
                                    modifier = Modifier.weight(1f),
                                    onClick = {
                                        audioMuted = !audioMuted
                                        audioCapturer?.setMuted(audioMuted)
                                        savePrefs()
                                        if (connectionState == "streaming") {
                                            CamSpeakNative.nativeSendCapabilities(currentCapsJson())
                                        }
                                    },
                                )
                                OverflowMenuButton()
                            }
                        }
                    }
                }

                // Update availability / status card (only appears after user checks for updates)
                if (updateStatusNote != null) {
                    Surface(
                        color = colors.surface,
                        shape = RoundedCornerShape(8.dp),
                        border = BorderStroke(
                            1.dp,
                            if (updateInfo?.updateAvailable == true) colors.primary else colors.outline,
                        ),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(
                            modifier = Modifier.padding(12.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = "Software update",
                                    style = MaterialTheme.typography.titleSmall,
                                    color = colors.onSurface,
                                )
                                Text(
                                    text = "Dismiss",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.onSurfaceVariant,
                                    modifier = Modifier.clickable { updateStatusNote = null },
                                )
                            }
                            Text(
                                text = updateStatusNote ?: "",
                                style = MaterialTheme.typography.bodySmall,
                                color = colors.onSurfaceVariant,
                            )
                            val avail = updateInfo
                            if (avail != null && avail.updateAvailable) {
                                Button(
                                    enabled = !installingUpdate,
                                    onClick = {
                                        installingUpdate = true
                                        updateStatusNote = "Downloading and verifying SHA-256..."
                                        scope.launch {
                                            val dl = withContext(Dispatchers.IO) {
                                                UpdateManager.downloadAndPromptInstall(this@MainActivity, avail)
                                            }
                                            installingUpdate = false
                                            dl.onSuccess { msg ->
                                                updateStatusNote = msg
                                            }.onFailure { err ->
                                                diagnostic = DiagnosticBanner(
                                                    code = "CS-UPD-902",
                                                    title = "Update download failed",
                                                    reason = err.message ?: "Verification failed",
                                                    suggestion = "Retry Check for updates or download from GitHub.",
                                                )
                                            }
                                        }
                                    },
                                    shape = RoundedCornerShape(6.dp),
                                    modifier = Modifier.fillMaxWidth(),
                                ) {
                                    Text(if (installingUpdate) "Verifying..." else "Download and install v${avail.latestVersion}")
                                }
                            }
                        }
                    }
                }

                // Connection & Pairing Card
                Surface(
                    color = colors.surface,
                    shape = RoundedCornerShape(8.dp),
                    border = BorderStroke(1.dp, colors.outline),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                text = "PC connection",
                                style = MaterialTheme.typography.titleSmall,
                                color = colors.onSurface,
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                ModeTab(
                                    label = "USB cable",
                                    selected = mode == "usb",
                                    onClick = {
                                        mode = "usb"
                                        savePrefs()
                                    },
                                )
                                ModeTab(
                                    label = "Wi-Fi LAN",
                                    selected = mode == "wifi",
                                    onClick = {
                                        mode = "wifi"
                                        savePrefs()
                                    },
                                )
                            }
                        }

                        if (mode == "usb") {
                            Text(
                                text = "USB mode tunnels over 127.0.0.1:$portText with ~2ms latency. With Auto-connect on, opening CamSpeak links automatically over USB or Wi-Fi.",
                                style = MaterialTheme.typography.bodySmall,
                                color = colors.onSurfaceVariant,
                            )
                        } else {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                OutlinedTextField(
                                    value = hostIp,
                                    onValueChange = { hostIp = it },
                                    label = { Text("PC IP address") },
                                    singleLine = true,
                                    textStyle = MaterialTheme.typography.labelSmall.copy(fontSize = 13.sp),
                                    modifier = Modifier.weight(1.6f),
                                )
                                OutlinedTextField(
                                    value = portText,
                                    onValueChange = { portText = it.filter { ch -> ch.isDigit() }.take(5) },
                                    label = { Text("Port") },
                                    singleLine = true,
                                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                                    textStyle = MaterialTheme.typography.labelSmall.copy(fontSize = 13.sp),
                                    modifier = Modifier.weight(0.9f),
                                )
                            }

                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                OutlinedButton(
                                    onClick = {
                                        if (streamSource != "camera") {
                                            resumeCameraAfterScreenShare()
                                        }
                                        qrScanning = !qrScanning
                                        cameraEncoder?.setQrScanEnabled(qrScanning)
                                    },
                                    shape = RoundedCornerShape(6.dp),
                                    modifier = Modifier.weight(1f),
                                ) {
                                    Text(if (qrScanning) "Cancel QR" else "Scan QR")
                                }
                                OutlinedButton(
                                    enabled = !discovering,
                                    onClick = {
                                        discovering = true
                                        scope.launch {
                                            val json = withContext(Dispatchers.IO) {
                                                CamSpeakNative.nativeDiscoverLanPc(1100)
                                            }
                                            val parsed = mutableListOf<DiscoveredPc>()
                                            try {
                                                val arr = JSONArray(json)
                                                for (i in 0 until arr.length()) {
                                                    val it = arr.getJSONObject(i)
                                                    parsed.add(
                                                        DiscoveredPc(
                                                            hostName = it.optString("host_name", "PC"),
                                                            ip = it.optString("ip", ""),
                                                            port = it.optInt("port", 47820),
                                                        )
                                                    )
                                                }
                                            } catch (_: Exception) {
                                            }
                                            discoveredPcs = parsed
                                            discovering = false
                                            if (parsed.isEmpty()) {
                                                diagnostic = DiagnosticBanner(
                                                    code = "CS-NET-102",
                                                    title = "No CamSpeak PC found on Wi-Fi",
                                                    reason = "No LAN discovery reply received on UDP port 47822.",
                                                    suggestion = "Ensure CamSpeak PC is running on the same Wi-Fi, or type its IP / scan QR.",
                                                )
                                            } else {
                                                diagnostic = null
                                                val first = parsed.first()
                                                hostIp = first.ip
                                                portText = first.port.toString()
                                                savePrefs()
                                            }
                                        }
                                    },
                                    shape = RoundedCornerShape(6.dp),
                                    modifier = Modifier.weight(1f),
                                ) {
                                    Text(if (discovering) "Scanning..." else "Find PC")
                                }
                            }

                            if (discoveredPcs.isNotEmpty()) {
                                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                    for (pc in discoveredPcs) {
                                        Row(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .clip(RoundedCornerShape(6.dp))
                                                .background(colors.surfaceVariant)
                                                .clickable {
                                                    hostIp = pc.ip
                                                    portText = pc.port.toString()
                                                    savePrefs()
                                                }
                                                .padding(horizontal = 10.dp, vertical = 8.dp),
                                            horizontalArrangement = Arrangement.SpaceBetween,
                                            verticalAlignment = Alignment.CenterVertically,
                                        ) {
                                            Text(pc.hostName, style = MaterialTheme.typography.labelMedium)
                                            Text(
                                                "${pc.ip}:${pc.port}",
                                                style = MaterialTheme.typography.labelSmall,
                                                color = colors.onSurfaceVariant,
                                            )
                                        }
                                    }
                                }
                            }
                        }

                        // 6-digit PIN + Connect / Reconnect / Disconnect row
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            OutlinedTextField(
                                value = pinText,
                                onValueChange = { pinText = it.filter { ch -> ch.isDigit() }.take(6) },
                                label = { Text("6-digit PIN") },
                                singleLine = true,
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                                textStyle = MaterialTheme.typography.labelSmall.copy(
                                    fontSize = 15.sp,
                                    letterSpacing = 2.sp,
                                ),
                                modifier = Modifier.weight(1f),
                            )

                            val active = connectionState == "streaming" || connectionState == "connecting"
                            Button(
                                onClick = {
                                    if (active) stopStreamConnection("User stopped stream", manual = true)
                                    else startStreamConnection()
                                },
                                shape = RoundedCornerShape(6.dp),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (active) colors.error else colors.primary,
                                    contentColor = if (active) Color.White else colors.onPrimary,
                                ),
                                modifier = Modifier
                                    .weight(1.1f)
                                    .height(54.dp),
                            ) {
                                Text(
                                    text = when (connectionState) {
                                        "streaming" -> "Disconnect"
                                        "connecting" -> "Cancel"
                                        else -> "Start stream"
                                    },
                                    fontFamily = PlusJakartaSans,
                                    fontWeight = FontWeight.SemiBold,
                                )
                            }
                        }

                        if (connectionState == "streaming" && connectedHostName.isNotEmpty()) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = "Connected to $connectedHostName · $framesSent frames",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.primary,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f),
                                )
                                Text(
                                    text = "Reconnect",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = colors.onSurface,
                                    modifier = Modifier
                                        .padding(start = 8.dp)
                                        .clip(RoundedCornerShape(4.dp))
                                        .border(1.dp, colors.outline, RoundedCornerShape(4.dp))
                                        .clickable { reconnectStream() }
                                        .padding(horizontal = 8.dp, vertical = 3.dp),
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    /**
     * Maps the portrait-locked TextureView camera buffer cleanly for both vertical (9:16) and
     * horizontal (16:9) camera holds:
     * - Vertical (90° / 270°): 1:1 uncropped fill inside the 9:16 side-by-side preview box.
     * - Horizontal (0° / 180°): un-stretches the portrait buffer back to true 1:1 pixels, scales
     *   to fill the 16:9 box cleanly, and rotates ±90° so the full horizontal scene displays
     *   upright inside the 16:9 box with zero 3x zoom crop and zero sideways distortion.
     */
    private fun updatePreviewTransform(view: TextureView, viewW: Int, viewH: Int) {
        if (viewW == 0 || viewH == 0 || activeWidth == 0 || activeHeight == 0) return
        val matrix = Matrix()
        val viewRect = RectF(0f, 0f, viewW.toFloat(), viewH.toFloat())
        val cx = viewRect.centerX()
        val cy = viewRect.centerY()
        val isPortraitOutput = (rotationDeg == 90 || rotationDeg == 270)

        if (!isPortraitOutput && viewW > viewH) {
            val bufferRect = RectF(0f, 0f, activeHeight.toFloat(), activeWidth.toFloat())
            bufferRect.offset(cx - bufferRect.centerX(), cy - bufferRect.centerY())
            matrix.setRectToRect(viewRect, bufferRect, Matrix.ScaleToFit.FILL)
            val scale = maxOf(
                viewW.toFloat() / activeWidth.toFloat(),
                viewH.toFloat() / activeHeight.toFloat(),
            )
            matrix.postScale(scale, scale, cx, cy)
            val previewRot = if (sensorBucketDeg == 90) 90f else -90f
            matrix.postRotate(previewRot, cx, cy)
        } else {
            val viewAspect = viewW.toFloat() / viewH.toFloat()
            val camAspect = activeHeight.toFloat() / activeWidth.toFloat()
            val scaleX: Float
            val scaleY: Float
            if (viewAspect > camAspect) {
                scaleX = 1f
                scaleY = viewAspect / camAspect
            } else {
                scaleX = camAspect / viewAspect
                scaleY = 1f
            }
            matrix.setScale(scaleX, scaleY, cx, cy)
        }
        view.setTransform(matrix)
    }
}

@Composable
private fun ScreenShareStatusCard(
    withFacecam: Boolean,
    pipCorner: PipCorner,
    facecamFacing: String,
    screenRotationDeg: Int,
    isStreaming: Boolean,
    videoPaused: Boolean,
    bitrateKbps: Int,
    rttMs: Int,
    onToggleFacecam: () -> Unit,
    onCycleCorner: () -> Unit,
    onFlipLens: () -> Unit,
    onRotateScreen: () -> Unit,
    onStopScreenShare: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        color = colors.surface,
        shape = RoundedCornerShape(8.dp),
        border = BorderStroke(1.dp, if (isStreaming) colors.primary else colors.outline),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .size(8.dp)
                            .clip(CircleShape)
                            .background(if (videoPaused) CamSpeakPalette.WarnDark else colors.primary),
                    )
                    Text(
                        text = if (withFacecam) "Screen + Facecam" else "Screen share",
                        style = MaterialTheme.typography.titleSmall,
                        color = colors.onSurface,
                    )
                }
                OverlayChip(
                    text = if (isStreaming) "1080p · $bitrateKbps kbps · ${rttMs}ms" else "1080p HD · Ready",
                )
            }

            // Visual layout preview showing the 16:9 Windows canvas, aspect-fitted phone screen,
            // and the live emerald corner facecam tile position.
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Canvas(
                    modifier = Modifier
                        .width(124.dp)
                        .height(70.dp)
                        .clip(RoundedCornerShape(6.dp))
                        .background(Color(0xFF0A0D10))
                        .border(1.dp, Color(0xFF26313B), RoundedCornerShape(6.dp)),
                ) {
                    val w = size.width
                    val h = size.height
                    // Centered portrait phone preview strip inside 16:9 canvas
                    val phoneW = h * 0.56f
                    val phoneH = h * 0.86f
                    val phoneX = (w - phoneW) / 2f
                    val phoneY = (h - phoneH) / 2f
                    drawRoundRect(
                        color = Color(0xFF1A222B),
                        topLeft = Offset(phoneX, phoneY),
                        size = Size(phoneW, phoneH),
                        cornerRadius = CornerRadius(4.dp.toPx(), 4.dp.toPx()),
                    )
                    drawRoundRect(
                        color = Color(0xFF33414E),
                        topLeft = Offset(phoneX, phoneY),
                        size = Size(phoneW, phoneH),
                        cornerRadius = CornerRadius(4.dp.toPx(), 4.dp.toPx()),
                        style = Stroke(width = 1.dp.toPx()),
                    )

                    if (withFacecam) {
                        val pipH = h * 0.42f
                        val pipW = pipH * 0.78f
                        val padX = w * 0.05f
                        val padY = h * 0.08f
                        val px = when (pipCorner) {
                            PipCorner.BOTTOM_LEFT, PipCorner.TOP_LEFT -> padX
                            PipCorner.BOTTOM_RIGHT, PipCorner.TOP_RIGHT -> w - padX - pipW
                        }
                        val py = when (pipCorner) {
                            PipCorner.TOP_LEFT, PipCorner.TOP_RIGHT -> padY
                            PipCorner.BOTTOM_LEFT, PipCorner.BOTTOM_RIGHT -> h - padY - pipH
                        }
                        drawRoundRect(
                            color = Color(0xFF14352B),
                            topLeft = Offset(px, py),
                            size = Size(pipW, pipH),
                            cornerRadius = CornerRadius(4.dp.toPx(), 4.dp.toPx()),
                        )
                        drawRoundRect(
                            color = Color(0xFF10B981),
                            topLeft = Offset(px, py),
                            size = Size(pipW, pipH),
                            cornerRadius = CornerRadius(4.dp.toPx(), 4.dp.toPx()),
                            style = Stroke(width = 1.4.dp.toPx()),
                        )
                        drawCircle(
                            color = Color(0xFF34D399),
                            radius = pipW * 0.22f,
                            center = Offset(px + pipW * 0.5f, py + pipH * 0.44f),
                        )
                    }
                }

                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(
                        text = if (videoPaused) {
                            "Screen share paused on Windows."
                        } else if (withFacecam) {
                            "Minimize CamSpeak to show any app. Your ${facecamFacing} camera stays in the ${pipCorner.label.lowercase()} corner."
                        } else {
                            "Minimize CamSpeak to share any app cleanly on Windows without mirroring."
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = if (videoPaused) CamSpeakPalette.WarnDark else colors.onSurfaceVariant,
                    )
                }
            }

            // Compact one-tap PiP + rotation controls row
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                CompactControlButton(
                    label = if (withFacecam) "Face: On" else "Face: Off",
                    active = withFacecam,
                    modifier = Modifier.weight(1f),
                    onClick = onToggleFacecam,
                )
                if (withFacecam) {
                    val shortCorner = when (pipCorner) {
                        PipCorner.BOTTOM_RIGHT -> "Corner: BR"
                        PipCorner.TOP_RIGHT -> "Corner: TR"
                        PipCorner.BOTTOM_LEFT -> "Corner: BL"
                        PipCorner.TOP_LEFT -> "Corner: TL"
                    }
                    CompactControlButton(
                        label = shortCorner,
                        active = false,
                        modifier = Modifier.weight(1f),
                        onClick = onCycleCorner,
                    )
                    CompactControlButton(
                        label = if (facecamFacing == "front") "Front" else "Back",
                        active = false,
                        modifier = Modifier.weight(0.75f),
                        onClick = onFlipLens,
                    )
                } else {
                    CompactControlButton(
                        label = "Rotate ${screenRotationDeg}°",
                        active = screenRotationDeg != 0,
                        modifier = Modifier.weight(1f),
                        onClick = onRotateScreen,
                    )
                    CompactControlButton(
                        label = "Camera",
                        active = false,
                        modifier = Modifier.weight(0.85f),
                        onClick = onStopScreenShare,
                    )
                }
            }
        }
    }
}

@Composable
private fun OverlayChip(text: String) {
    Box(
        modifier = Modifier
            .clip(RoundedCornerShape(6.dp))
            .background(Color(0xCC101418))
            .border(1.dp, Color(0x2EFFFFFF), RoundedCornerShape(6.dp))
            .padding(horizontal = 8.dp, vertical = 4.dp),
    ) {
        Text(
            text = text,
            fontFamily = JetBrainsMono,
            fontSize = 11.sp,
            color = Color(0xFFEEF2F6),
        )
    }
}

@Composable
private fun ModeTab(label: String, selected: Boolean, onClick: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Box(
        modifier = Modifier
            .clip(RoundedCornerShape(6.dp))
            .background(if (selected) colors.surfaceVariant else Color.Transparent)
            .border(
                1.dp,
                if (selected) colors.primary else colors.outline,
                RoundedCornerShape(6.dp),
            )
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp, vertical = 5.dp),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium,
            color = if (selected) colors.onSurface else colors.onSurfaceVariant,
        )
    }
}

@Composable
private fun CompactControlButton(
    label: String,
    active: Boolean,
    danger: Boolean = false,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val borderCol = when {
        danger -> colors.error
        active -> colors.primary
        else -> colors.outline
    }
    Box(
        modifier = modifier
            .height(34.dp)
            .clip(RoundedCornerShape(6.dp))
            .background(if (active) colors.surfaceVariant else Color.Transparent)
            .border(1.dp, borderCol, RoundedCornerShape(6.dp))
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium,
            color = if (danger) colors.error else colors.onSurface,
            maxLines = 1,
        )
    }
}

@Composable
private fun AudioVuBar(
    level: Float,
    accent: Color,
    track: Color,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        val segments = 24
        val gap = 3.dp.toPx()
        val segW = (size.width - gap * (segments - 1)) / segments
        val lit = (level.coerceIn(0f, 1f) * segments).toInt()
        for (i in 0 until segments) {
            val col = when {
                i >= lit -> track
                i >= 20 -> Color(0xFFDC2626)
                i >= 15 -> Color(0xFFD97706)
                else -> accent
            }
            drawRoundRect(
                color = col,
                topLeft = Offset(i * (segW + gap), 0f),
                size = Size(segW.coerceAtLeast(2f), size.height),
                cornerRadius = CornerRadius(2.dp.toPx(), 2.dp.toPx()),
            )
        }
    }
}

@Composable
private fun CamSpeakMarkIcon(modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val s = size.minDimension
        drawRoundRect(
            color = Color(0xFF13181D),
            size = Size(s, s),
            cornerRadius = CornerRadius(s * 0.24f, s * 0.24f),
        )
        drawRoundRect(
            color = Color(0xFF26313B),
            size = Size(s, s),
            cornerRadius = CornerRadius(s * 0.24f, s * 0.24f),
            style = Stroke(width = s * 0.035f),
        )
        val cx = s * 0.43f
        val cy = s * 0.50f
        drawCircle(
            color = Color(0xFFF3F6F8),
            radius = s * 0.20f,
            center = Offset(cx, cy),
            style = Stroke(width = s * 0.065f),
        )
        drawCircle(
            color = Color(0xFF10B981),
            radius = s * 0.072f,
            center = Offset(cx, cy),
        )
        drawArc(
            color = Color(0xFF10B981),
            startAngle = -42f,
            sweepAngle = 84f,
            useCenter = false,
            topLeft = Offset(s * 0.50f, s * 0.30f),
            size = Size(s * 0.28f, s * 0.40f),
            style = Stroke(width = s * 0.058f, cap = StrokeCap.Round),
        )
        drawArc(
            color = Color(0x7810B981),
            startAngle = -42f,
            sweepAngle = 84f,
            useCenter = false,
            topLeft = Offset(s * 0.55f, s * 0.21f),
            size = Size(s * 0.34f, s * 0.58f),
            style = Stroke(width = s * 0.052f, cap = StrokeCap.Round),
        )
    }
}
