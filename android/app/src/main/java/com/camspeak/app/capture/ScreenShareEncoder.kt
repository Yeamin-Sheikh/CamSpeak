package com.camspeak.app.capture

import android.annotation.SuppressLint
import android.content.Context
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.DisplayMetrics
import android.view.Surface
import android.view.WindowManager
import com.camspeak.app.nativebridge.CamSpeakNative
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Hardware-accelerated Android Screen Share + optional Corner Facecam H.264 encoder.
 *
 * Cross-OEM resilience:
 * - Uses `VideoCodecHelper` progressive H.264 encoder tiers (never crashes on Exynos, Qualcomm,
 *   MediaTek, or Xiaomi encoders that reject `KEY_LATENCY` or `KEY_PREPEND_HEADER_TO_SYNC_FRAMES`).
 * - Manually prepends SPS/PPS on IDR keyframes when the encoder omits inline headers.
 * - Uses real supported FPS ranges and AF modes on the corner facecam lens.
 * - If OpenGL ES EGL surface initialization ever fails on an unusual GPU driver, falls back
 *   automatically to direct `VirtualDisplay -> MediaCodec` surface capture so screen sharing
 *   still works cleanly.
 */
class ScreenShareEncoder(
    private val context: Context,
    private val onProjectionStopped: () -> Unit,
    private val onError: (code: String, title: String, reason: String, suggestion: String) -> Unit,
) {
    private val cameraManager = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
    private val displayManager = context.getSystemService(Context.DISPLAY_SERVICE) as DisplayManager
    private var bgThread: HandlerThread? = null
    private var bgHandler: Handler? = null

    private var mediaProjection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var currentVdW: Int = 0
    private var currentVdH: Int = 0
    private var currentDpi: Int = 320
    private var mediaCodec: MediaCodec? = null
    private var encoderSurface: Surface? = null
    private var compositor: GlPipCompositor? = null

    private var camDevice: CameraDevice? = null
    private var camSession: CameraCaptureSession? = null

    private var outWidth = 1920
    private var outHeight = 1080
    private val outFps = 30
    private val outBitrateKbps = 10000

    private var activeCamInfo: CameraInfoItem? = null
    private var facecamEnabled: Boolean = true
    private var streamingActive: Boolean = false
    private var rotationDeg: Int = 0
    private val videoPaused = AtomicBoolean(false)
    private val running = AtomicBoolean(false)
    private var latestSpsPps: ByteArray? = null

    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
        override fun onDisplayChanged(displayId: Int) {
            if (!running.get() || displayId != android.view.Display.DEFAULT_DISPLAY) return
            val (dispW, dispH, dpi) = currentDisplayMetrics()
            resizeCaptureIfNeeded(dispW, dispH, dpi)
        }
    }

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onCapturedContentResize(width: Int, height: Int) {
            if (!running.get() || width <= 0 || height <= 0) return
            resizeCaptureIfNeeded(width, height, currentDpi)
        }

        override fun onStop() {
            if (running.getAndSet(false)) {
                stopInternal()
                onProjectionStopped()
            }
        }
    }

    fun isRunning(): Boolean = running.get()

    fun outputWidth(): Int = outWidth

    fun outputHeight(): Int = outHeight

    fun setStreamingActive(active: Boolean) {
        streamingActive = active
        if (active) {
            CamSpeakNative.nativePushVideoConfig(
                outWidth,
                outHeight,
                outFps,
                rotationDeg,
                latestSpsPps ?: ByteArray(0),
            )
            requestKeyframe()
        }
    }

    fun setRotation(deg: Int) {
        rotationDeg = ((deg / 90) * 90).mod(360)
        if (streamingActive) {
            CamSpeakNative.nativePushVideoConfig(
                outWidth,
                outHeight,
                outFps,
                rotationDeg,
                latestSpsPps ?: ByteArray(0),
            )
        }
    }

    fun setVideoPaused(paused: Boolean) {
        val prev = videoPaused.getAndSet(paused)
        if (paused == prev) {
            if (!paused) requestKeyframe()
            return
        }
        bgHandler?.post {
            if (!running.get()) return@post
            if (paused) {
                closeFacecam()
                compositor?.clearCameraFrame()
            } else {
                val info = activeCamInfo
                if (facecamEnabled && info != null && compositor != null) {
                    openFacecam(info)
                }
                requestKeyframe()
            }
        }
    }

    fun setPipCorner(corner: PipCorner) {
        compositor?.pipCorner = corner
    }

    fun setFacecamEnabled(enabled: Boolean, camInfo: CameraInfoItem?) {
        facecamEnabled = enabled
        activeCamInfo = camInfo
        compositor?.facecamEnabled = enabled
        bgHandler?.post {
            if (!running.get()) return@post
            if (enabled && camInfo != null && compositor != null) {
                openFacecam(camInfo)
            } else {
                closeFacecam()
                compositor?.clearCameraFrame()
            }
        }
    }

    fun switchFacecamLens(camInfo: CameraInfoItem) {
        activeCamInfo = camInfo
        if (!facecamEnabled || !running.get() || compositor == null) return
        bgHandler?.post {
            closeFacecam()
            openFacecam(camInfo)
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

    fun start(
        projection: MediaProjection,
        enableFacecam: Boolean,
        facecamInfo: CameraInfoItem?,
        corner: PipCorner,
        currentlyStreaming: Boolean,
    ) {
        stop()
        startThread()
        running.set(true)
        rotationDeg = 0
        outWidth = 1920
        outHeight = 1080
        streamingActive = currentlyStreaming
        facecamEnabled = enableFacecam
        activeCamInfo = facecamInfo
        mediaProjection = projection

        val (dispW, dispH, dpi) = currentDisplayMetrics()
        currentDpi = dpi

        try {
            // Configure MediaCodec first so we know exact negotiated output dimensions (1920x1080
            // or 1280x720 fallback on older SoCs) before computing 1:1 VirtualDisplay pixels.
            setupMediaCodec()
            val encSurf = encoderSurface ?: throw IllegalStateException("Encoder surface unavailable")
            val (vdW, vdH) = computeVirtualDisplaySize(dispW, dispH)
            currentVdW = vdW
            currentVdH = vdH

            // Android 14+ requires registering MediaProjection.Callback BEFORE createVirtualDisplay().
            projection.registerCallback(projectionCallback, bgHandler)

            val targetSurface: Surface
            val targetVdW: Int
            val targetVdH: Int

            // Prefer OpenGL ES compositor (1:1 aspect-fitted screen + live HD facecam PiP + steady 30fps).
            // If GPU/EGL init fails on an exotic driver, fall back to direct VirtualDisplay -> MediaCodec.
            val (initCamW, initCamH) = pickBestFacecamSize(facecamInfo)
            val glComp = try {
                GlPipCompositor(encSurf, outWidth, outHeight, outFps).apply {
                    facecamEnabled = enableFacecam
                    pipCorner = corner
                    start(vdW, vdH, initCamW, initCamH)
                }
            } catch (_: Throwable) {
                null
            }

            if (glComp != null && glComp.screenInputSurface != null) {
                compositor = glComp
                targetSurface = glComp.screenInputSurface!!
                targetVdW = vdW
                targetVdH = vdH
            } else {
                // Direct fallback: feed VirtualDisplay directly into hardware MediaCodec surface.
                targetSurface = encSurf
                targetVdW = outWidth
                targetVdH = outHeight
                currentVdW = outWidth
                currentVdH = outHeight
            }

            virtualDisplay = projection.createVirtualDisplay(
                "CamSpeakScreen",
                targetVdW,
                targetVdH,
                dpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                targetSurface,
                null,
                bgHandler,
            )
            displayManager.registerDisplayListener(displayListener, bgHandler)

            if (enableFacecam && facecamInfo != null && compositor != null) {
                bgHandler?.post { openFacecam(facecamInfo) }
            }
            if (currentlyStreaming) {
                CamSpeakNative.nativePushVideoConfig(outWidth, outHeight, outFps, rotationDeg, ByteArray(0))
                requestKeyframe()
            }
        } catch (e: Exception) {
            stop()
            onError(
                "CS-CAM-402",
                "Screen share could not start",
                e.message ?: e.javaClass.simpleName,
                "Grant Android screen capture permission and try again.",
            )
        }
    }

    /**
     * Computes exact 1:1 target pixels inside `outWidth x outHeight` so Android SurfaceFlinger
     * renders UI text once at exact destination pixel resolution and OpenGL blits 1:1 without
     * blurry double-downscaling.
     */
    private fun computeVirtualDisplaySize(srcW: Int, srcH: Int): Pair<Int, Int> {
        val safeSrcW = srcW.coerceAtLeast(320).toFloat()
        val safeSrcH = srcH.coerceAtLeast(320).toFloat()
        val scale = minOf(outWidth.toFloat() / safeSrcW, outHeight.toFloat() / safeSrcH, 1f)
        val w = ((safeSrcW * scale).toInt() and 0xFFFE).coerceIn(240, outWidth)
        val h = ((safeSrcH * scale).toInt() and 0xFFFE).coerceIn(240, outHeight)
        return Pair(w, h)
    }

    /**
     * Picks sharp HD capture resolution (`1280x720` or `1920x1080`) for the corner facecam lens
     * instead of throttling down to blurry `640x480` VGA.
     */
    private fun pickBestFacecamSize(info: CameraInfoItem?): Pair<Int, Int> {
        if (info == null || info.resolutions.isEmpty()) return Pair(1280, 720)
        val chosen = info.resolutions.firstOrNull { it.width == 1280 && it.height == 720 }
            ?: info.resolutions.firstOrNull { it.width == 1920 && it.height == 1080 }
            ?: info.resolutions.filter { it.width <= 1920 && it.height <= 1080 }
                .maxByOrNull { it.width * it.height }
            ?: info.resolutions.first()
        return Pair(chosen.width, chosen.height)
    }

    private fun resizeCaptureIfNeeded(rawW: Int, rawH: Int, dpi: Int) {
        if (compositor == null) return
        val (newW, newH) = computeVirtualDisplaySize(rawW, rawH)
        if (newW == currentVdW && newH == currentVdH) return
        currentVdW = newW
        currentVdH = newH
        currentDpi = dpi
        try {
            compositor?.updateScreenBufferSize(newW, newH)
            virtualDisplay?.resize(newW, newH, dpi)
        } catch (_: Exception) {
        }
    }

    fun stop() {
        running.set(false)
        stopInternal()
        stopThread()
    }

    private fun startThread() {
        if (bgThread == null) {
            bgThread = HandlerThread("CamSpeakScreenShare").also { it.start() }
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
        try { displayManager.unregisterDisplayListener(displayListener) } catch (_: Exception) {}
        closeFacecam()
        try { virtualDisplay?.release() } catch (_: Exception) {}
        virtualDisplay = null

        try { mediaProjection?.unregisterCallback(projectionCallback) } catch (_: Exception) {}
        try { mediaProjection?.stop() } catch (_: Exception) {}
        mediaProjection = null

        try { compositor?.stop() } catch (_: Exception) {}
        compositor = null

        try { mediaCodec?.stop() } catch (_: Exception) {}
        try { mediaCodec?.release() } catch (_: Exception) {}
        mediaCodec = null

        try { encoderSurface?.release() } catch (_: Exception) {}
        encoderSurface = null
        latestSpsPps = null
    }

    @SuppressLint("MissingPermission")
    private fun openFacecam(info: CameraInfoItem) {
        closeFacecam()
        val handler = bgHandler ?: return
        val comp = compositor ?: return
        val chars = try {
            cameraManager.getCameraCharacteristics(info.id)
        } catch (_: Exception) {
            null
        }
        val (camW, camH) = pickBestFacecamSize(info)
        comp.updateCameraParams(camW, camH, info.sensorOrientation, info.facing == "front")

        try {
            cameraManager.openCamera(
                info.id,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        if (!running.get() || !facecamEnabled || videoPaused.get()) {
                            camera.close()
                            return
                        }
                        camDevice = camera
                        val surf = compositor?.cameraInputSurface ?: return
                        try {
                            val req = try {
                                camera.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
                            } catch (_: Exception) {
                                camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
                            }.apply {
                                addTarget(surf)
                                if (chars != null) {
                                    CapabilityProbe.chooseBestAfMode(chars)?.let { af ->
                                        set(CaptureRequest.CONTROL_AF_MODE, af)
                                    }
                                    CapabilityProbe.chooseBestFpsRange(chars, 30)?.let { rng ->
                                        set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, rng)
                                    }
                                }
                                set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON)
                            }
                            @Suppress("DEPRECATION")
                            camera.createCaptureSession(
                                listOf(surf),
                                object : CameraCaptureSession.StateCallback() {
                                    override fun onConfigured(session: CameraCaptureSession) {
                                        if (!running.get() || !facecamEnabled || videoPaused.get()) {
                                            session.close()
                                            return
                                        }
                                        camSession = session
                                        try {
                                            session.setRepeatingRequest(req.build(), null, handler)
                                        } catch (_: Exception) {
                                        }
                                    }

                                    override fun onConfigureFailed(session: CameraCaptureSession) {}
                                },
                                handler,
                            )
                        } catch (_: Exception) {
                        }
                    }

                    override fun onDisconnected(camera: CameraDevice) {
                        camera.close()
                        if (camDevice === camera) camDevice = null
                    }

                    override fun onError(camera: CameraDevice, error: Int) {
                        camera.close()
                        if (camDevice === camera) camDevice = null
                    }
                },
                handler,
            )
        } catch (_: Exception) {
        }
    }

    private fun closeFacecam() {
        try { camSession?.close() } catch (_: Exception) {}
        camSession = null
        try { camDevice?.close() } catch (_: Exception) {}
        camDevice = null
    }

    private fun currentDisplayMetrics(): Triple<Int, Int, Int> {
        val wm = context.getSystemService(Context.WINDOW_SERVICE) as WindowManager
        val dm = context.resources.displayMetrics
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = wm.currentWindowMetrics.bounds
            Triple(bounds.width().coerceAtLeast(320), bounds.height().coerceAtLeast(320), dm.densityDpi.coerceAtLeast(160))
        } else {
            val out = DisplayMetrics()
            @Suppress("DEPRECATION")
            wm.defaultDisplay.getRealMetrics(out)
            Triple(out.widthPixels.coerceAtLeast(320), out.heightPixels.coerceAtLeast(320), out.densityDpi.coerceAtLeast(160))
        }
    }

    private fun setupMediaCodec() {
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
                                CamSpeakNative.nativePushVideoConfig(outWidth, outHeight, outFps, rotationDeg, data)
                            }
                        } else if (streamingActive && !videoPaused.get()) {
                            val outFrame = VideoCodecHelper.ensureSpsPpsOnKeyframe(
                                frame = data,
                                isKey = isKey,
                                cachedSpsPps = latestSpsPps,
                            )
                            CamSpeakNative.nativePushVideoFrame(outFrame, info.presentationTimeUs, isKey)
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
                    "Screen encoder interrupted",
                    e.diagnosticInfo,
                    "Switch back to Camera or restart screen sharing.",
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
                        CamSpeakNative.nativePushVideoConfig(outWidth, outHeight, outFps, rotationDeg, combined)
                    }
                } else if (streamingActive) {
                    CamSpeakNative.nativePushVideoConfig(outWidth, outHeight, outFps, rotationDeg, ByteArray(0))
                }
            }
        }

        val configured = VideoCodecHelper.createAndConfigureAvcEncoder(
            requestedWidth = outWidth,
            requestedHeight = outHeight,
            fps = outFps,
            bitrateKbps = outBitrateKbps,
            callback = callback,
            callbackHandler = bgHandler,
            preferHighProfile = true,
            iFrameIntervalSec = 2,
        )
        outWidth = configured.width
        outHeight = configured.height
        mediaCodec = configured.codec
        encoderSurface = configured.inputSurface
    }
}
