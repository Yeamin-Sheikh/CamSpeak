package com.camspeak.app.capture

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.ImageFormat
import android.graphics.SurfaceTexture
import android.hardware.camera2.*
import android.media.ImageReader
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.view.Surface
import com.camspeak.app.nativebridge.CamSpeakNative
import com.google.zxing.BinaryBitmap
import com.google.zxing.MultiFormatReader
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Hardware-accelerated Camera2 -> Surface -> MediaCodec H.264 encoder.
 *
 * Cross-OEM compatibility guarantees:
 * - Uses `VideoCodecHelper` progressive tiers so Samsung, Xiaomi, Qualcomm, MediaTek, Pixel,
 *   and software fallback encoders all configure cleanly without `KEY_LATENCY` crashes.
 * - Manually prepends cached SPS/PPS onto IDR keyframes if the encoder rejected
 *   `KEY_PREPEND_HEADER_TO_SYNC_FRAMES`.
 * - Probes real `CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES` and `CONTROL_AF_AVAILABLE_MODES`
 *   per lens instead of hardcoding fixed `[30, 30]` or unsupported AF modes.
 * - Reuses the running MediaCodec across `TextureView` attach/detach so rapid session restarts
 *   never exhaust hardware encoder slots.
 * - Automatically retries at a conservative fallback resolution (`640x480`) if a LEGACY/LIMITED
 *   Camera2 HAL rejects dual-surface capture session configuration.
 */
class CameraEncoder(
    private val context: Context,
    private val onError: (code: String, title: String, reason: String, suggestion: String) -> Unit,
    private val onQrDetected: (String) -> Unit,
) {
    private val cameraManager = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
    private var bgThread: HandlerThread? = null
    private var bgHandler: Handler? = null

    private var cameraDevice: CameraDevice? = null
    private var captureSession: CameraCaptureSession? = null
    private var previewBuilder: CaptureRequest.Builder? = null

    private var mediaCodec: MediaCodec? = null
    private var encoderSurface: Surface? = null
    private var codecConfiguredW: Int = 0
    private var codecConfiguredH: Int = 0
    private var codecConfiguredFps: Int = 0
    private var codecConfiguredBitrate: Int = 0

    private var qrImageReader: ImageReader? = null
    private val qrReader = MultiFormatReader()

    @Volatile
    private var previewTexture: SurfaceTexture? = null
    private var previewSurface: Surface? = null

    private var cameraId: String = "0"
    private var width: Int = 1280
    private var height: Int = 720
    private var fps: Int = 30
    private var bitrateKbps: Int = 4500
    private var rotationDeg: Int = 0
    private var torchEnabled: Boolean = false
    private var qrScanEnabled: Boolean = false
    private var streamingActive: Boolean = false
    private var fallbackAttempted: Boolean = false
    @Volatile
    private var openingCamera: Boolean = false

    private val videoPaused = AtomicBoolean(false)
    private val running = AtomicBoolean(false)
    private var latestSpsPps: ByteArray? = null
    private var lastQrDecodeMs: Long = 0

    fun setPreviewTexture(st: SurfaceTexture?) {
        val prev = previewTexture
        previewTexture = st
        if (st === prev) return
        if (st != null && running.get() && (!videoPaused.get() || qrScanEnabled)) {
            bgHandler?.post {
                if (!running.get() || (videoPaused.get() && !qrScanEnabled)) return@post
                if (cameraDevice != null) {
                    reconfigureSessionKeepingCodec()
                } else if (!openingCamera) {
                    // If openCamera() is already in flight, onOpened() will pick up previewTexture
                    // automatically — avoiding a duplicate openCamera() call that kicks off the HAL.
                    openCamera()
                }
            }
        }
    }

    /**
     * Physically powers down Camera2 + MediaCodec when paused so the Android green camera
     * privacy dot turns off, battery is saved, and other apps can use the camera freely.
     * Re-opens Camera2 seamlessly when unpaused (or while QR scanning is active).
     */
    fun setVideoPaused(paused: Boolean) {
        val prev = videoPaused.getAndSet(paused)
        if (!running.get()) return
        if (paused == prev) {
            if (!paused && cameraDevice != null) requestKeyframe()
            return
        }
        bgHandler?.post {
            if (!running.get()) return@post
            if (paused && !qrScanEnabled) {
                stopInternal()
            } else if (!paused) {
                if (cameraDevice == null && !openingCamera) {
                    openCamera()
                } else if (cameraDevice != null) {
                    requestKeyframe()
                }
            }
        }
    }

    fun setStreamingActive(active: Boolean) {
        streamingActive = active
        if (active) {
            // Immediately push VideoConfig (even with empty SPS/PPS if pending) and request IDR.
            CamSpeakNative.nativePushVideoConfig(
                width,
                height,
                fps,
                rotationDeg,
                latestSpsPps ?: ByteArray(0),
            )
            requestKeyframe()
        }
    }

    fun setQrScanEnabled(enabled: Boolean) {
        if (qrScanEnabled == enabled) return
        qrScanEnabled = enabled
        if (!running.get()) return
        bgHandler?.post {
            if (!running.get()) return@post
            if (enabled) {
                if (cameraDevice == null && !openingCamera) {
                    openCamera()
                } else if (cameraDevice != null) {
                    reconfigureSessionKeepingCodec()
                }
            } else if (videoPaused.get()) {
                // Camera was only woken temporarily for QR scanning; power hardware back down.
                stopInternal()
            } else if (cameraDevice != null) {
                reconfigureSessionKeepingCodec()
            }
        }
    }

    fun setRotation(deg: Int) {
        rotationDeg = ((deg / 90) * 90).mod(360)
        if (streamingActive) {
            CamSpeakNative.nativePushVideoConfig(
                width,
                height,
                fps,
                rotationDeg,
                latestSpsPps ?: ByteArray(0),
            )
        }
    }

    fun setTorch(enabled: Boolean) {
        torchEnabled = enabled
        applyRepeatingRequest()
    }

    fun triggerAutofocus() {
        val session = captureSession ?: return
        val builder = previewBuilder ?: return
        val handler = bgHandler ?: return
        try {
            builder.set(
                CaptureRequest.CONTROL_AF_TRIGGER,
                CaptureRequest.CONTROL_AF_TRIGGER_START,
            )
            session.capture(builder.build(), null, handler)
            builder.set(
                CaptureRequest.CONTROL_AF_TRIGGER,
                CaptureRequest.CONTROL_AF_TRIGGER_IDLE,
            )
            session.setRepeatingRequest(builder.build(), null, handler)
        } catch (_: Exception) {
        }
    }

    fun requestKeyframe() {
        val codec = mediaCodec ?: return
        try {
            val params = Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            }
            codec.setParameters(params)
        } catch (_: Exception) {
        }
    }

    fun configureAndStart(
        camId: String,
        w: Int,
        h: Int,
        targetFps: Int,
        targetBitrateKbps: Int,
        rotDeg: Int,
    ) {
        cameraId = camId
        width = w.coerceAtLeast(320)
        height = h.coerceAtLeast(240)
        fps = targetFps.coerceIn(15, 60)
        bitrateKbps = targetBitrateKbps.coerceIn(800, 16000)
        rotationDeg = ((rotDeg / 90) * 90).mod(360)
        fallbackAttempted = false

        stopInternal()
        startThread()
        running.set(true)
        // Do not power up Camera2 hardware if the user has Cam: Off (unless QR scanning is active).
        if (!videoPaused.get() || qrScanEnabled) {
            bgHandler?.post {
                if (running.get() && (!videoPaused.get() || qrScanEnabled)) {
                    openCamera()
                }
            }
        }
    }

    fun stop() {
        running.set(false)
        stopInternal()
        stopThread()
    }

    private fun startThread() {
        if (bgThread == null) {
            bgThread = HandlerThread("CamSpeakCamera").also { it.start() }
            bgHandler = Handler(bgThread!!.looper)
        }
    }

    private fun stopThread() {
        bgThread?.quitSafely()
        try {
            bgThread?.join(500)
        } catch (_: Exception) {
        }
        bgThread = null
        bgHandler = null
    }

    private fun stopInternal() {
        openingCamera = false
        try { captureSession?.close() } catch (_: Exception) {}
        captureSession = null

        try { cameraDevice?.close() } catch (_: Exception) {}
        cameraDevice = null

        releaseMediaCodec()

        try { qrImageReader?.close() } catch (_: Exception) {}
        qrImageReader = null

        try { previewSurface?.release() } catch (_: Exception) {}
        previewSurface = null
    }

    private fun releaseMediaCodec() {
        try { mediaCodec?.stop() } catch (_: Exception) {}
        try { mediaCodec?.release() } catch (_: Exception) {}
        mediaCodec = null
        try { encoderSurface?.release() } catch (_: Exception) {}
        encoderSurface = null
        codecConfiguredW = 0
        codecConfiguredH = 0
        codecConfiguredFps = 0
        codecConfiguredBitrate = 0
        latestSpsPps = null
    }

    @SuppressLint("MissingPermission")
    private fun openCamera() {
        val handler = bgHandler ?: return
        if (openingCamera || cameraDevice != null) return
        openingCamera = true
        try {
            // Verify requested cameraId actually exists on this device; otherwise fall back to first valid lens.
            val availableIds = try {
                cameraManager.cameraIdList
            } catch (_: Exception) {
                emptyArray()
            }
            if (availableIds.isEmpty()) {
                openingCamera = false
                onError(
                    "CS-CAM-402",
                    "No Android camera found",
                    "CameraManager reported zero camera sensors on this device.",
                    "Check camera permission in Android App Settings and restart CamSpeak.",
                )
                return
            }
            if (!availableIds.contains(cameraId)) {
                cameraId = availableIds.first()
            }

            cameraManager.openCamera(
                cameraId,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        openingCamera = false
                        if (!running.get() || (videoPaused.get() && !qrScanEnabled)) {
                            camera.close()
                            return
                        }
                        cameraDevice = camera
                        createEncoderAndSession(reuseCodecIfMatching = false)
                    }

                    override fun onDisconnected(camera: CameraDevice) {
                        openingCamera = false
                        camera.close()
                        if (cameraDevice === camera) cameraDevice = null
                        onError(
                            "CS-CAM-402",
                            "Phone camera disconnected",
                            "Another app or Android system policy reclaimed camera $cameraId.",
                            "Return to CamSpeak and tap Reconnect to reopen the camera.",
                        )
                    }

                    override fun onError(camera: CameraDevice, error: Int) {
                        openingCamera = false
                        camera.close()
                        if (cameraDevice === camera) cameraDevice = null
                        val why = when (error) {
                            ERROR_CAMERA_IN_USE -> "Camera is currently in use by another app."
                            ERROR_MAX_CAMERAS_IN_USE -> "Too many camera clients are open simultaneously."
                            ERROR_CAMERA_DISABLED -> "Camera is disabled by device privacy switch or policy."
                            ERROR_CAMERA_DEVICE -> "Camera hardware encountered a recoverable device fault."
                            ERROR_CAMERA_SERVICE -> "Android camera service restarted unexpectedly."
                            else -> "Camera2 error code $error."
                        }
                        onError(
                            "CS-CAM-402",
                            "Could not open camera $cameraId",
                            why,
                            "Close other camera apps, verify camera permission, and retry.",
                        )
                    }
                },
                handler,
            )
        } catch (se: SecurityException) {
            openingCamera = false
            onError(
                "CS-CAM-402",
                "Camera permission required",
                "Android denied access to camera $cameraId: ${se.message}",
                "Grant Camera permission in Android App Info and reopen CamSpeak.",
            )
        } catch (e: Exception) {
            openingCamera = false
            onError(
                "CS-CAM-402",
                "Failed to open phone camera",
                e.message ?: e.javaClass.simpleName,
                "Switch to another lens or lower the video quality.",
            )
        }
    }

    private fun reconfigureSessionKeepingCodec() {
        if (cameraDevice != null && running.get()) {
            try { captureSession?.close() } catch (_: Exception) {}
            captureSession = null
            createEncoderAndSession(reuseCodecIfMatching = true)
        }
    }

    private fun createEncoderAndSession(reuseCodecIfMatching: Boolean) {
        val device = cameraDevice ?: return
        val handler = bgHandler ?: return

        val chars = try {
            cameraManager.getCameraCharacteristics(cameraId)
        } catch (_: Exception) {
            null
        }

        // Only recreate MediaCodec when dimensions/fps/bitrate changed or no codec exists yet.
        val canReuse = reuseCodecIfMatching &&
            mediaCodec != null &&
            encoderSurface != null &&
            encoderSurface?.isValid == true &&
            codecConfiguredW == width &&
            codecConfiguredH == height &&
            codecConfiguredFps == fps &&
            codecConfiguredBitrate == bitrateKbps

        if (!canReuse) {
            try {
                setupMediaCodec()
            } catch (e: Exception) {
                // Report encoder failure clearly, yet STILL attach previewSurface below so the user
                // sees their live camera viewfinder rather than a silent black box.
                onError(
                    "CS-CAM-401",
                    "H.264 encoder setup failed",
                    "Could not initialize ${width}x${height}@${fps}fps encoder: ${e.message}",
                    "Lower video quality to 480p or 720p in the three-dot menu and reconnect.",
                )
            }
        }

        val surfaces = mutableListOf<Surface>()
        encoderSurface?.takeIf { it.isValid }?.let { surfaces.add(it) }

        previewTexture?.let { st ->
            val prevSize = if (chars != null) {
                CapabilityProbe.chooseBestPreviewSize(chars, width, height)
            } else {
                android.util.Size(width, height)
            }
            try {
                st.setDefaultBufferSize(prevSize.width, prevSize.height)
                previewSurface?.release()
                previewSurface = Surface(st)
                if (previewSurface?.isValid == true) {
                    surfaces.add(previewSurface!!)
                }
            } catch (_: Exception) {
            }
        }

        qrImageReader?.close()
        qrImageReader = null
        if (qrScanEnabled) {
            try {
                val reader = ImageReader.newInstance(640, 480, ImageFormat.YUV_420_888, 2)
                reader.setOnImageAvailableListener({ ir ->
                    val img = ir.acquireLatestImage() ?: return@setOnImageAvailableListener
                    try {
                        val now = System.currentTimeMillis()
                        if (now - lastQrDecodeMs >= 220) {
                            lastQrDecodeMs = now
                            decodeQrFromYuv(img)?.let { uri ->
                                onQrDetected(uri)
                            }
                        }
                    } finally {
                        img.close()
                    }
                }, handler)
                qrImageReader = reader
                surfaces.add(reader.surface)
            } catch (_: Exception) {
            }
        }

        if (surfaces.isEmpty()) return

        try {
            val builder = try {
                device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
            } catch (_: Exception) {
                device.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
            }
            for (s in surfaces) {
                builder.addTarget(s)
            }
            if (chars != null) {
                CapabilityProbe.chooseBestAfMode(chars)?.let { afMode ->
                    builder.set(CaptureRequest.CONTROL_AF_MODE, afMode)
                }
                CapabilityProbe.chooseBestFpsRange(chars, fps)?.let { fpsRange ->
                    builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fpsRange)
                }
            }
            builder.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON)
            if (chars?.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true) {
                builder.set(
                    CaptureRequest.FLASH_MODE,
                    if (torchEnabled) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF,
                )
            }
            previewBuilder = builder

            @Suppress("DEPRECATION")
            device.createCaptureSession(
                surfaces,
                object : CameraCaptureSession.StateCallback() {
                    override fun onConfigured(session: CameraCaptureSession) {
                        if (!running.get() || (videoPaused.get() && !qrScanEnabled)) {
                            session.close()
                            return
                        }
                        captureSession = session
                        applyRepeatingRequest()
                    }

                    override fun onConfigureFailed(session: CameraCaptureSession) {
                        // Many LEGACY/LIMITED Camera2 HALs reject dual-surface 1080p/720p sessions;
                        // automatically step down once to a sensor-verified ~640x480 size before reporting failure.
                        if (!fallbackAttempted && (width > 640 || height > 480)) {
                            fallbackAttempted = true
                            val safe = if (chars != null) {
                                CapabilityProbe.chooseBestPreviewSize(chars, 640, 480)
                            } else {
                                android.util.Size(640, 480)
                            }
                            width = (safe.width.coerceAtLeast(320) and 0xFFFE)
                            height = (safe.height.coerceAtLeast(240) and 0xFFFE)
                            fps = 30
                            bitrateKbps = 2500
                            createEncoderAndSession(reuseCodecIfMatching = false)
                            return
                        }
                        onError(
                            "CS-CAM-402",
                            "Camera stream configuration failed",
                            "Camera $cameraId rejected ${width}x${height} capture session.",
                            "Try Switch cam or lower Video quality in the three-dot menu.",
                        )
                    }
                },
                handler,
            )
        } catch (e: Exception) {
            onError(
                "CS-CAM-402",
                "Capture session error",
                e.message ?: e.javaClass.simpleName,
                "Restart streaming or select another camera lens.",
            )
        }
    }

    private fun applyRepeatingRequest() {
        val session = captureSession ?: return
        val builder = previewBuilder ?: return
        val handler = bgHandler ?: return
        try {
            val hasFlash = try {
                cameraManager.getCameraCharacteristics(cameraId)
                    .get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
            } catch (_: Exception) {
                false
            }
            if (hasFlash) {
                builder.set(
                    CaptureRequest.FLASH_MODE,
                    if (torchEnabled) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF,
                )
            }
            session.setRepeatingRequest(builder.build(), null, handler)
        } catch (_: Exception) {
        }
    }

    private fun setupMediaCodec() {
        releaseMediaCodec()

        val callback = object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(mc: MediaCodec, index: Int) {}

            override fun onOutputBufferAvailable(
                mc: MediaCodec,
                index: Int,
                info: MediaCodec.BufferInfo,
            ) {
                try {
                    val buf = mc.getOutputBuffer(index)
                    if (buf != null && info.size > 0) {
                        buf.position(info.offset)
                        buf.limit(info.offset + info.size)
                        val data = ByteArray(info.size)
                        buf.get(data)

                        val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                        val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0

                        if (isConfig) {
                            latestSpsPps = data
                            if (streamingActive) {
                                CamSpeakNative.nativePushVideoConfig(
                                    width,
                                    height,
                                    fps,
                                    rotationDeg,
                                    data,
                                )
                            }
                        } else if (streamingActive && !videoPaused.get()) {
                            val outFrame = VideoCodecHelper.ensureSpsPpsOnKeyframe(
                                frame = data,
                                isKey = isKey,
                                cachedSpsPps = latestSpsPps,
                            )
                            CamSpeakNative.nativePushVideoFrame(
                                outFrame,
                                info.presentationTimeUs,
                                isKey,
                            )
                        }
                    }
                } catch (_: Exception) {
                } finally {
                    try {
                        mc.releaseOutputBuffer(index, false)
                    } catch (_: Exception) {
                    }
                }
            }

            override fun onError(mc: MediaCodec, e: MediaCodec.CodecException) {
                onError(
                    "CS-CAM-401",
                    "Video encoder interrupted",
                    e.diagnosticInfo,
                    "CamSpeak will reinitialize the encoder on reconnect.",
                )
            }

            override fun onOutputFormatChanged(mc: MediaCodec, format: MediaFormat) {
                val csd0 = format.getByteBuffer("csd-0")
                val csd1 = format.getByteBuffer("csd-1")
                if (csd0 != null) {
                    val b0 = ByteArray(csd0.remaining()).also { csd0.duplicate().get(it) }
                    val b1 = if (csd1 != null) {
                        ByteArray(csd1.remaining()).also { csd1.duplicate().get(it) }
                    } else {
                        ByteArray(0)
                    }
                    val combined = b0 + b1
                    latestSpsPps = combined
                    if (streamingActive) {
                        CamSpeakNative.nativePushVideoConfig(width, height, fps, rotationDeg, combined)
                    }
                } else if (streamingActive) {
                    CamSpeakNative.nativePushVideoConfig(width, height, fps, rotationDeg, ByteArray(0))
                }
            }
        }

        val configured = VideoCodecHelper.createAndConfigureAvcEncoder(
            requestedWidth = width,
            requestedHeight = height,
            fps = fps,
            bitrateKbps = bitrateKbps,
            callback = callback,
            callbackHandler = bgHandler,
        )
        width = configured.width
        height = configured.height
        mediaCodec = configured.codec
        encoderSurface = configured.inputSurface
        codecConfiguredW = width
        codecConfiguredH = height
        codecConfiguredFps = fps
        codecConfiguredBitrate = bitrateKbps

        if (streamingActive) {
            CamSpeakNative.nativePushVideoConfig(width, height, fps, rotationDeg, ByteArray(0))
        }
    }

    private fun decodeQrFromYuv(img: android.media.Image): String? {
        val plane = img.planes.firstOrNull() ?: return null
        val yBuf = plane.buffer
        val rowStride = plane.rowStride
        val w = img.width
        val h = img.height
        val yBytes = ByteArray(w * h)
        if (rowStride == w) {
            yBuf.get(yBytes)
        } else {
            val row = ByteArray(rowStride)
            for (r in 0 until h) {
                val avail = yBuf.remaining().coerceAtMost(rowStride)
                yBuf.get(row, 0, avail)
                System.arraycopy(row, 0, yBytes, r * w, w)
            }
        }
        return try {
            val source = PlanarYUVLuminanceSource(yBytes, w, h, 0, 0, w, h, false)
            val bitmap = BinaryBitmap(HybridBinarizer(source))
            val res = qrReader.decodeWithState(bitmap)
            res.text
        } catch (_: Exception) {
            null
        } finally {
            qrReader.reset()
        }
    }
}
