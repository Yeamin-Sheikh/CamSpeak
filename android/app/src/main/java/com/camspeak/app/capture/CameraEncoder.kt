package com.camspeak.app.capture

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.ImageFormat
import android.graphics.SurfaceTexture
import android.hardware.camera2.*
import android.media.ImageReader
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Range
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
 * Why Surface-to-Surface encoding:
 * Camera2 writes frames directly into the SoC's hardware H.264 encoder surface on the GPU/ISP
 * without ever copying raw 1080p YUV frames through Java heap memory. That keeps latency minimal,
 * battery cool, and frame pacing steady across budget and flagship Android chips alike.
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
    private var qrImageReader: ImageReader? = null
    private val qrReader = MultiFormatReader()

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

    private val videoPaused = AtomicBoolean(false)
    private val running = AtomicBoolean(false)
    private var latestSpsPps: ByteArray? = null
    private var lastQrDecodeMs: Long = 0

    fun setPreviewTexture(st: SurfaceTexture?) {
        previewTexture = st
        if (st != null && running.get() && (!videoPaused.get() || qrScanEnabled)) {
            bgHandler?.post {
                if (!running.get() || (videoPaused.get() && !qrScanEnabled)) return@post
                if (cameraDevice != null) {
                    restartSession()
                } else {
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
                if (cameraDevice == null) {
                    openCamera()
                } else {
                    requestKeyframe()
                }
            }
        }
    }

    fun setStreamingActive(active: Boolean) {
        streamingActive = active
        if (active) {
            // Immediately push cached SPS/PPS and force a fresh IDR keyframe so PC displays frame 1 instantly.
            latestSpsPps?.let { cfg ->
                CamSpeakNative.nativePushVideoConfig(width, height, fps, rotationDeg, cfg)
            }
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
                if (cameraDevice == null) {
                    openCamera()
                } else {
                    restartSession()
                }
            } else if (videoPaused.get()) {
                // Camera was only woken temporarily for QR scanning; power hardware back down.
                stopInternal()
            } else if (cameraDevice != null) {
                restartSession()
            }
        }
    }

    fun setRotation(deg: Int) {
        rotationDeg = ((deg / 90) * 90).mod(360)
        latestSpsPps?.let { cfg ->
            if (streamingActive) {
                CamSpeakNative.nativePushVideoConfig(width, height, fps, rotationDeg, cfg)
            }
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
        width = w
        height = h
        fps = targetFps.coerceIn(15, 60)
        bitrateKbps = targetBitrateKbps.coerceIn(800, 16000)
        rotationDeg = ((rotDeg / 90) * 90).mod(360)

        stopInternal()
        startThread()
        running.set(true)
        // Do not power up Camera2 hardware if the user has Cam: Off (unless QR scanning is active).
        if (!videoPaused.get() || qrScanEnabled) {
            openCamera()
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
        try {
            captureSession?.close()
        } catch (_: Exception) {
        }
        captureSession = null

        try {
            cameraDevice?.close()
        } catch (_: Exception) {
        }
        cameraDevice = null

        try {
            mediaCodec?.stop()
        } catch (_: Exception) {
        }
        try {
            mediaCodec?.release()
        } catch (_: Exception) {
        }
        mediaCodec = null

        try {
            encoderSurface?.release()
        } catch (_: Exception) {
        }
        encoderSurface = null

        try {
            qrImageReader?.close()
        } catch (_: Exception) {
        }
        qrImageReader = null

        try {
            previewSurface?.release()
        } catch (_: Exception) {
        }
        previewSurface = null
    }

    @SuppressLint("MissingPermission")
    private fun openCamera() {
        val handler = bgHandler ?: return
        try {
            cameraManager.openCamera(
                cameraId,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        if (!running.get() || (videoPaused.get() && !qrScanEnabled)) {
                            camera.close()
                            return
                        }
                        cameraDevice = camera
                        createEncoderAndSession()
                    }

                    override fun onDisconnected(camera: CameraDevice) {
                        camera.close()
                        cameraDevice = null
                        onError(
                            "CS-CAM-402",
                            "Phone camera disconnected",
                            "Another app or Android system policy reclaimed camera $cameraId.",
                            "Return to CamSpeak and tap Start Streaming to reopen the camera.",
                        )
                    }

                    override fun onError(camera: CameraDevice, error: Int) {
                        camera.close()
                        cameraDevice = null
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
            onError(
                "CS-CAM-402",
                "Camera permission required",
                "Android denied access to camera $cameraId: ${se.message}",
                "Grant Camera permission in the permission prompt or Android App Info.",
            )
        } catch (e: Exception) {
            onError(
                "CS-CAM-402",
                "Failed to open phone camera",
                e.message ?: e.javaClass.simpleName,
                "Switch to another lens or lower the target resolution.",
            )
        }
    }

    private fun restartSession() {
        bgHandler?.post {
            if (cameraDevice != null && running.get()) {
                try {
                    captureSession?.close()
                } catch (_: Exception) {
                }
                captureSession = null
                createEncoderAndSession()
            }
        }
    }

    private fun createEncoderAndSession() {
        val device = cameraDevice ?: return
        val handler = bgHandler ?: return

        try {
            setupMediaCodec()
        } catch (e: Exception) {
            onError(
                "CS-CAM-401",
                "Hardware H.264 encoder setup failed",
                "Could not initialize ${width}x${height}@${fps}fps encoder: ${e.message}",
                "Try switching to 720p 30fps in Settings.",
            )
            return
        }

        val surfaces = mutableListOf<Surface>()
        encoderSurface?.let { surfaces.add(it) }

        previewTexture?.let { st ->
            st.setDefaultBufferSize(width, height)
            previewSurface?.release()
            previewSurface = Surface(st)
            surfaces.add(previewSurface!!)
        }

        qrImageReader?.close()
        qrImageReader = null
        if (qrScanEnabled) {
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
        }

        try {
            val builder = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
            for (s in surfaces) {
                builder.addTarget(s)
            }
            builder.set(
                CaptureRequest.CONTROL_AF_MODE,
                CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO,
            )
            builder.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON)
            builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, Range(fps.coerceAtMost(30), fps))
            builder.set(
                CaptureRequest.FLASH_MODE,
                if (torchEnabled) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF,
            )
            previewBuilder = builder

            @Suppress("DEPRECATION")
            device.createCaptureSession(
                surfaces,
                object : CameraCaptureSession.StateCallback() {
                    override fun onConfigured(session: CameraCaptureSession) {
                        if (!running.get()) {
                            session.close()
                            return
                        }
                        captureSession = session
                        applyRepeatingRequest()
                    }

                    override fun onConfigureFailed(session: CameraCaptureSession) {
                        onError(
                            "CS-CAM-402",
                            "Camera stream configuration failed",
                            "Camera $cameraId rejected ${width}x${height} capture session.",
                            "Switch to 720p 30fps or select the primary back lens.",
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
            builder.set(
                CaptureRequest.FLASH_MODE,
                if (torchEnabled) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF,
            )
            session.setRepeatingRequest(builder.build(), null, handler)
        } catch (_: Exception) {
        }
    }

    private fun setupMediaCodec() {
        try {
            mediaCodec?.stop()
        } catch (_: Exception) {
        }
        try {
            mediaCodec?.release()
        } catch (_: Exception) {
        }
        encoderSurface?.release()

        val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(
                MediaFormat.KEY_COLOR_FORMAT,
                MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface,
            )
            setInteger(MediaFormat.KEY_BIT_RATE, bitrateKbps * 1000)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LATENCY, 1)
            }
        }

        codec.setCallback(
            object : MediaCodec.Callback() {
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
                                CamSpeakNative.nativePushVideoFrame(
                                    data,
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
                    }
                }
            },
            bgHandler,
        )

        codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        encoderSurface = codec.createInputSurface()
        codec.start()
        mediaCodec = codec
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
