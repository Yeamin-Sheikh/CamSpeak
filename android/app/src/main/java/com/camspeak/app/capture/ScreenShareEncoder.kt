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
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.DisplayMetrics
import android.util.Range
import android.view.Surface
import android.view.WindowManager
import com.camspeak.app.nativebridge.CamSpeakNative
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Hardware-accelerated Android Screen Share + optional Corner Facecam H.264 encoder.
 *
 * Captures the Android screen via `MediaProjection` + `VirtualDisplay` into an OpenGL ES
 * texture, optionally composites a live Camera2 facecam in any corner via `GlPipCompositor`,
 * and feeds the composited 1280x720 30fps stream directly into hardware `MediaCodec` -> Rust JNI.
 *
 * Emits `rotationDeg = 0` so text on the shared screen renders razor-sharp and upright on Windows
 * with zero CPU rotation or mirroring distortion.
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

    private val outWidth = 1280
    private val outHeight = 720
    private val outFps = 30
    private val outBitrateKbps = 5500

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

    fun setStreamingActive(active: Boolean) {
        streamingActive = active
        if (active) {
            // Always push VideoConfig (even with empty SPS/PPS when KEY_PREPEND_HEADER_TO_SYNC_FRAMES
            // embeds SPS/PPS in IDR frames) so PC immediately receives rotationDeg = 0.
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
                // Release Camera2 facecam hardware while sharing is paused.
                closeFacecam()
                compositor?.clearCameraFrame()
            } else {
                val info = activeCamInfo
                if (facecamEnabled && info != null) {
                    openFacecam(info)
                }
                requestKeyframe()
            }
        }
    }

    fun setPipCorner(corner: PipCorner) {
        compositor?.pipCorner = corner
    }

    /**
     * Toggles the corner facecam overlay live without interrupting the active screen share.
     */
    fun setFacecamEnabled(enabled: Boolean, camInfo: CameraInfoItem?) {
        facecamEnabled = enabled
        activeCamInfo = camInfo
        compositor?.facecamEnabled = enabled
        bgHandler?.post {
            if (!running.get()) return@post
            if (enabled && camInfo != null) {
                openFacecam(camInfo)
            } else {
                closeFacecam()
                compositor?.clearCameraFrame()
            }
        }
    }

    fun switchFacecamLens(camInfo: CameraInfoItem) {
        activeCamInfo = camInfo
        if (!facecamEnabled || !running.get()) return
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
        streamingActive = currentlyStreaming
        facecamEnabled = enableFacecam
        activeCamInfo = facecamInfo
        mediaProjection = projection

        val (dispW, dispH, dpi) = currentDisplayMetrics()
        val (vdW, vdH) = computeVirtualDisplaySize(dispW, dispH)
        currentVdW = vdW
        currentVdH = vdH
        currentDpi = dpi

        try {
            setupMediaCodec()
            val encSurf = encoderSurface ?: throw IllegalStateException("Encoder surface unavailable")
            val comp = GlPipCompositor(encSurf, outWidth, outHeight, outFps).apply {
                facecamEnabled = enableFacecam
                pipCorner = corner
            }
            comp.start(vdW, vdH, 640, 480)
            compositor = comp

            projection.registerCallback(projectionCallback, bgHandler)
            val screenSurf = comp.screenInputSurface ?: throw IllegalStateException("GL screen surface missing")
            virtualDisplay = projection.createVirtualDisplay(
                "CamSpeakScreen",
                vdW,
                vdH,
                dpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                screenSurf,
                null,
                bgHandler,
            )
            displayManager.registerDisplayListener(displayListener, bgHandler)

            if (enableFacecam && facecamInfo != null) {
                bgHandler?.post { openFacecam(facecamInfo) }
            }
            // Push VideoConfig immediately so PC resets rotation from Camera's 90° to 0°
            // without waiting for csd-0 (which Android 12+ omits when prepending SPS/PPS to IDR).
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

    private fun computeVirtualDisplaySize(srcW: Int, srcH: Int): Pair<Int, Int> {
        // Keep VirtualDisplay crisp yet memory-light (longest side <= 1280px, even dimensions).
        val scale = (1280f / maxOf(srcW, srcH).coerceAtLeast(1)).coerceAtMost(1f)
        val w = ((srcW * scale).toInt() and 0xFFFE).coerceAtLeast(320)
        val h = ((srcH * scale).toInt() and 0xFFFE).coerceAtLeast(320)
        return Pair(w, h)
    }

    private fun resizeCaptureIfNeeded(rawW: Int, rawH: Int, dpi: Int) {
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
        // Pick a lightweight 4:3/16:9 size (e.g. 640x480 or 1280x720) ideal for a crisp corner PiP.
        val pref = info.resolutions.minByOrNull { kotlin.math.abs(it.width - 640) }
        val camW = pref?.width ?: 640
        val camH = pref?.height ?: 480
        comp.updateCameraParams(camW, camH, info.sensorOrientation, info.facing == "front")

        try {
            cameraManager.openCamera(
                info.id,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        if (!running.get() || !facecamEnabled) {
                            camera.close()
                            return
                        }
                        camDevice = camera
                        val surf = compositor?.cameraInputSurface ?: return
                        try {
                            val req = camera.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                                addTarget(surf)
                                set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
                                set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON)
                                set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, Range(15, 30))
                            }
                            @Suppress("DEPRECATION")
                            camera.createCaptureSession(
                                listOf(surf),
                                object : CameraCaptureSession.StateCallback() {
                                    override fun onConfigured(session: CameraCaptureSession) {
                                        if (!running.get() || !facecamEnabled) {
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
            Triple(bounds.width(), bounds.height(), dm.densityDpi.coerceAtLeast(160))
        } else {
            val out = DisplayMetrics()
            @Suppress("DEPRECATION")
            wm.defaultDisplay.getRealMetrics(out)
            Triple(out.widthPixels, out.heightPixels, out.densityDpi.coerceAtLeast(160))
        }
    }

    private fun setupMediaCodec() {
        val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, outWidth, outHeight).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, outBitrateKbps * 1000)
            setInteger(MediaFormat.KEY_FRAME_RATE, outFps)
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
                                    CamSpeakNative.nativePushVideoConfig(outWidth, outHeight, outFps, rotationDeg, data)
                                }
                            } else if (streamingActive && !videoPaused.get()) {
                                CamSpeakNative.nativePushVideoFrame(data, info.presentationTimeUs, isKey)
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
            },
            bgHandler,
        )

        codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        encoderSurface = codec.createInputSurface()
        codec.start()
        mediaCodec = codec
    }
}
