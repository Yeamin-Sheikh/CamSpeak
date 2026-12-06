package com.camspeak.app.capture

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.Matrix
import android.os.Handler
import android.os.HandlerThread
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.FloatBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

enum class PipCorner(val key: String, val label: String) {
    BOTTOM_RIGHT("bottom_right", "Bottom-right"),
    TOP_RIGHT("top_right", "Top-right"),
    BOTTOM_LEFT("bottom_left", "Bottom-left"),
    TOP_LEFT("top_left", "Top-left");

    fun next(): PipCorner = entries[(ordinal + 1) % entries.size]

    companion object {
        fun fromKey(k: String?): PipCorner = entries.firstOrNull { it.key == k } ?: BOTTOM_RIGHT
    }
}

/**
 * Zero-copy OpenGL ES 2.0 + EGL14 GPU compositor for CamSpeak Screen Share + Corner Facecam.
 *
 * Pipeline:
 * - VirtualDisplay (Android MediaProjection) -> GL_TEXTURE_EXTERNAL_OES #1 (`screenSurface`)
 * - Camera2 (Front or Back lens, optional)   -> GL_TEXTURE_EXTERNAL_OES #2 (`cameraSurface`)
 * - Fragment shader composites aspect-fitted phone screen over a dark matte slate canvas,
 *   then draws an anti-aliased rounded-corner Picture-in-Picture facecam card with a subtle
 *   emerald hairline border straight into the hardware H.264 MediaCodec input surface.
 *
 * A steady 30 fps render ticker guarantees smooth facecam motion and keeps the encrypted H.264
 * feed alive even when static content is displayed on the Android screen.
 */
class GlPipCompositor(
    private val encoderInputSurface: Surface,
    private val outWidth: Int,
    private val outHeight: Int,
    private val fps: Int,
) {
    private var glThread: HandlerThread? = null
    private var glHandler: Handler? = null

    private var eglDisplay: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var eglContext: EGLContext = EGL14.EGL_NO_CONTEXT
    private var eglSurface: EGLSurface = EGL14.EGL_NO_SURFACE

    private var screenTexId: Int = 0
    private var camTexId: Int = 0
    private var screenSurfaceTexture: SurfaceTexture? = null
    private var camSurfaceTexture: SurfaceTexture? = null

    @Volatile
    var screenInputSurface: Surface? = null
        private set

    @Volatile
    var cameraInputSurface: Surface? = null
        private set

    private var screenProgram: Int = 0
    private var pipProgram: Int = 0

    private val running = AtomicBoolean(false)
    private val screenFrameReady = AtomicBoolean(false)
    private val camFrameReady = AtomicBoolean(false)
    private val hasScreenFrame = AtomicBoolean(false)
    private val hasCamFrame = AtomicBoolean(false)

    // Dynamic source geometry & PiP preferences (safe across threads via @Volatile)
    @Volatile var screenSrcWidth: Int = outWidth
    @Volatile var screenSrcHeight: Int = outHeight
    @Volatile var camSrcWidth: Int = 640
    @Volatile var camSrcHeight: Int = 480
    @Volatile var camSensorOrientation: Int = 270
    @Volatile var camIsFront: Boolean = true
    @Volatile var facecamEnabled: Boolean = true
    @Volatile var pipCorner: PipCorner = PipCorner.BOTTOM_RIGHT

    private val screenStMatrix = FloatArray(16)
    private val camStMatrix = FloatArray(16)
    private val mvpMatrix = FloatArray(16)
    private val camExtraMatrix = FloatArray(16)
    private val camCombinedMatrix = FloatArray(16)

    // Full-quad vertices: (x, y, u, v) in triangle-strip order.
    private val quadBuffer: FloatBuffer = ByteBuffer
        .allocateDirect(16 * 4)
        .order(ByteOrder.nativeOrder())
        .asFloatBuffer()
        .apply {
            put(
                floatArrayOf(
                    -1f, -1f, 0f, 0f,
                     1f, -1f, 1f, 0f,
                    -1f,  1f, 0f, 1f,
                     1f,  1f, 1f, 1f,
                )
            )
            position(0)
        }

    private val frameIntervalMs: Long = (1000L / fps.coerceIn(15, 60)).coerceAtLeast(16L)

    private val renderTick = object : Runnable {
        override fun run() {
            if (!running.get()) return
            try {
                drawFrame()
            } catch (_: Exception) {
            }
            glHandler?.postDelayed(this, frameIntervalMs)
        }
    }

    /**
     * Initializes EGL14, OpenGL shaders, and both OES input Surfaces synchronously so callers
     * can immediately attach VirtualDisplay and Camera2 targets.
     */
    fun start(screenBufW: Int, screenBufH: Int, camBufW: Int, camBufH: Int) {
        screenSrcWidth = screenBufW
        screenSrcHeight = screenBufH
        camSrcWidth = camBufW
        camSrcHeight = camBufH

        val thread = HandlerThread("CamSpeakGlPip").also { it.start() }
        val handler = Handler(thread.looper)
        glThread = thread
        glHandler = handler

        val latch = CountDownLatch(1)
        var initError: Throwable? = null
        handler.post {
            try {
                initEgl()
                initGlResources(screenBufW, screenBufH, camBufW, camBufH)
                running.set(true)
                handler.post(renderTick)
            } catch (t: Throwable) {
                initError = t
            } finally {
                latch.countDown()
            }
        }
        latch.await(4, TimeUnit.SECONDS)
        initError?.let { throw RuntimeException("GL compositor init failed: ${it.message}", it) }
    }

    fun updateScreenBufferSize(w: Int, h: Int) {
        if (w <= 0 || h <= 0) return
        screenSrcWidth = w
        screenSrcHeight = h
        glHandler?.post {
            try {
                screenSurfaceTexture?.setDefaultBufferSize(w, h)
            } catch (_: Exception) {
            }
        }
    }

    fun updateCameraParams(w: Int, h: Int, sensorDeg: Int, isFront: Boolean) {
        camSrcWidth = w.coerceAtLeast(160)
        camSrcHeight = h.coerceAtLeast(120)
        camSensorOrientation = sensorDeg
        camIsFront = isFront
        hasCamFrame.set(false)
        glHandler?.post {
            try {
                camSurfaceTexture?.setDefaultBufferSize(camSrcWidth, camSrcHeight)
            } catch (_: Exception) {
            }
        }
    }

    fun clearCameraFrame() {
        hasCamFrame.set(false)
    }

    fun stop() {
        running.set(false)
        val handler = glHandler
        if (handler != null) {
            val latch = CountDownLatch(1)
            handler.removeCallbacks(renderTick)
            handler.post {
                try {
                    releaseGlAndEgl()
                } catch (_: Exception) {
                } finally {
                    latch.countDown()
                }
            }
            latch.await(2, TimeUnit.SECONDS)
        }
        glThread?.quitSafely()
        try {
            glThread?.join(500)
        } catch (_: Exception) {
        }
        glThread = null
        glHandler = null
    }

    private fun initEgl() {
        eglDisplay = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        check(eglDisplay != EGL14.EGL_NO_DISPLAY) { "eglGetDisplay failed" }

        val version = IntArray(2)
        check(EGL14.eglInitialize(eglDisplay, version, 0, version, 1)) { "eglInitialize failed" }

        // Try RGBA8888 + EGL_RECORDABLE_ANDROID first, then progressively fall back across
        // RGB888 and non-recordable configs so Adreno, Mali, Exynos, and PowerVR GPUs all succeed.
        val configCandidates = listOf(
            intArrayOf(
                EGL14.EGL_RED_SIZE, 8,
                EGL14.EGL_GREEN_SIZE, 8,
                EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_ALPHA_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
                EGL_RECORDABLE_ANDROID, 1,
                EGL14.EGL_NONE,
            ),
            intArrayOf(
                EGL14.EGL_RED_SIZE, 8,
                EGL14.EGL_GREEN_SIZE, 8,
                EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
                EGL_RECORDABLE_ANDROID, 1,
                EGL14.EGL_NONE,
            ),
            intArrayOf(
                EGL14.EGL_RED_SIZE, 8,
                EGL14.EGL_GREEN_SIZE, 8,
                EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_ALPHA_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
                EGL14.EGL_NONE,
            ),
            intArrayOf(
                EGL14.EGL_RED_SIZE, 8,
                EGL14.EGL_GREEN_SIZE, 8,
                EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
                EGL14.EGL_NONE,
            ),
        )
        var chosenConfig: EGLConfig? = null
        val configs = arrayOfNulls<EGLConfig>(1)
        val numConfigs = IntArray(1)
        for (attrs in configCandidates) {
            if (EGL14.eglChooseConfig(eglDisplay, attrs, 0, configs, 0, configs.size, numConfigs, 0) &&
                numConfigs[0] > 0 &&
                configs[0] != null
            ) {
                chosenConfig = configs[0]
                break
            }
        }
        check(chosenConfig != null) { "eglChooseConfig failed across all GLES2 profiles" }

        val ctxAttribs = intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE)
        eglContext = EGL14.eglCreateContext(eglDisplay, chosenConfig, EGL14.EGL_NO_CONTEXT, ctxAttribs, 0)
        check(eglContext != EGL14.EGL_NO_CONTEXT) { "eglCreateContext failed" }

        val surfAttribs = intArrayOf(EGL14.EGL_NONE)
        eglSurface = EGL14.eglCreateWindowSurface(eglDisplay, chosenConfig, encoderInputSurface, surfAttribs, 0)
        check(eglSurface != EGL14.EGL_NO_SURFACE) { "eglCreateWindowSurface failed" }

        check(EGL14.eglMakeCurrent(eglDisplay, eglSurface, eglSurface, eglContext)) {
            "eglMakeCurrent failed"
        }
    }

    private fun initGlResources(screenW: Int, screenH: Int, camW: Int, camH: Int) {
        screenProgram = buildProgram(VERTEX_SHADER, SCREEN_FRAGMENT_SHADER)
        pipProgram = buildProgram(VERTEX_SHADER, PIP_FRAGMENT_SHADER)

        val texIds = IntArray(2)
        GLES20.glGenTextures(2, texIds, 0)
        screenTexId = texIds[0]
        camTexId = texIds[1]

        for (tid in texIds) {
            GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, tid)
            GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
            GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
            GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
            GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
        }

        screenSurfaceTexture = SurfaceTexture(screenTexId).apply {
            setDefaultBufferSize(screenW, screenH)
            setOnFrameAvailableListener({
                screenFrameReady.set(true)
            }, glHandler)
        }
        screenInputSurface = Surface(screenSurfaceTexture)

        camSurfaceTexture = SurfaceTexture(camTexId).apply {
            setDefaultBufferSize(camW, camH)
            setOnFrameAvailableListener({
                camFrameReady.set(true)
            }, glHandler)
        }
        cameraInputSurface = Surface(camSurfaceTexture)

        Matrix.setIdentityM(screenStMatrix, 0)
        Matrix.setIdentityM(camStMatrix, 0)
    }

    private fun drawFrame() {
        if (screenFrameReady.getAndSet(false)) {
            screenSurfaceTexture?.updateTexImage()
            screenSurfaceTexture?.getTransformMatrix(screenStMatrix)
            hasScreenFrame.set(true)
        }
        if (camFrameReady.getAndSet(false)) {
            camSurfaceTexture?.updateTexImage()
            camSurfaceTexture?.getTransformMatrix(camStMatrix)
            hasCamFrame.set(true)
        }

        GLES20.glViewport(0, 0, outWidth, outHeight)
        // Grounded dark slate studio matte matching CamSpeak desktop UI (#0E1216)
        GLES20.glClearColor(0.055f, 0.071f, 0.086f, 1.0f)
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)

        // 1. Aspect-fit phone screen cleanly onto the 1080p output frame with 1:1 texel parity.
        val outAspect = outWidth.toFloat() / outHeight.toFloat()
        val srcAspect = screenSrcWidth.toFloat() / screenSrcHeight.toFloat().coerceAtLeast(1f)
        val isPortraitScreen = screenSrcHeight > screenSrcWidth
        val screenSx: Float
        val screenSy: Float
        if (srcAspect > outAspect) {
            screenSx = 1f
            screenSy = outAspect / srcAspect
        } else {
            screenSx = srcAspect / outAspect
            screenSy = 1f
        }
        if (hasScreenFrame.get()) {
            Matrix.setIdentityM(mvpMatrix, 0)
            Matrix.scaleM(mvpMatrix, 0, screenSx, screenSy, 1f)
            drawQuad(screenProgram, screenTexId, mvpMatrix, screenStMatrix, isPip = false)
        }

        // 2. Composite crisp HD rounded-corner facecam overlay when active.
        // For portrait phone screen share, place the large HD facecam cleanly inside the open
        // dark matte space beside the phone screen so zero phone UI buttons or text are covered.
        // For landscape screen share, float a sleek rounded corner PiP card cleanly over the corner.
        if (facecamEnabled && hasCamFrame.get()) {
            GLES20.glEnable(GLES20.GL_BLEND)
            GLES20.glBlendFunc(GLES20.GL_SRC_ALPHA, GLES20.GL_ONE_MINUS_SRC_ALPHA)

            val pipAspect = 0.78f // 4:5 flattering portrait facecam framing
            val pipHFrac: Float
            val pipWFrac: Float
            val centerX: Float
            val centerY: Float

            if (isPortraitScreen && screenSx < 0.62f) {
                // Spacious side matte available on both left (-1..-screenSx) and right (screenSx..1).
                val sideSpanNdc = 1f - screenSx
                val maxWFrac = (sideSpanNdc * 0.42f).coerceIn(0.10f, 0.24f)
                val idealHFrac = 0.50f
                val idealWFrac = (idealHFrac * pipAspect) / outAspect
                if (idealWFrac <= maxWFrac) {
                    pipWFrac = idealWFrac
                    pipHFrac = idealHFrac
                } else {
                    pipWFrac = maxWFrac
                    pipHFrac = (pipWFrac * outAspect) / pipAspect
                }
                val isLeft = pipCorner == PipCorner.BOTTOM_LEFT || pipCorner == PipCorner.TOP_LEFT
                val isTop = pipCorner == PipCorner.TOP_LEFT || pipCorner == PipCorner.TOP_RIGHT
                centerX = if (isLeft) {
                    -screenSx - sideSpanNdc * 0.5f
                } else {
                    screenSx + sideSpanNdc * 0.5f
                }
                val marginY = 0.08f
                centerY = if (isTop) {
                    1f - marginY - pipHFrac
                } else {
                    -1f + marginY + pipHFrac
                }
            } else {
                pipHFrac = 0.38f
                pipWFrac = (pipHFrac * pipAspect) / outAspect
                val marginX = 0.028f
                val marginY = 0.048f
                val left = when (pipCorner) {
                    PipCorner.BOTTOM_LEFT, PipCorner.TOP_LEFT -> -1f + marginX * 2f
                    PipCorner.BOTTOM_RIGHT, PipCorner.TOP_RIGHT -> 1f - marginX * 2f - pipWFrac * 2f
                }
                val bottom = when (pipCorner) {
                    PipCorner.BOTTOM_LEFT, PipCorner.BOTTOM_RIGHT -> -1f + marginY * 2f
                    PipCorner.TOP_LEFT, PipCorner.TOP_RIGHT -> 1f - marginY * 2f - pipHFrac * 2f
                }
                centerX = left + pipWFrac
                centerY = bottom + pipHFrac
            }

            Matrix.setIdentityM(mvpMatrix, 0)
            Matrix.translateM(mvpMatrix, 0, centerX, centerY, 0f)
            Matrix.scaleM(mvpMatrix, 0, pipWFrac, pipHFrac, 1f)

            // Center-crop camera texture cleanly into the 4:5 PiP box + mirror horizontally for front selfie lens.
            val camPortraitAspect = camSrcHeight.toFloat() / camSrcWidth.toFloat().coerceAtLeast(1f)
            val cropU: Float
            val cropV: Float
            if (camPortraitAspect > pipAspect) {
                cropU = pipAspect / camPortraitAspect
                cropV = 1f
            } else {
                cropU = 1f
                cropV = camPortraitAspect / pipAspect
            }

            Matrix.setIdentityM(camExtraMatrix, 0)
            Matrix.translateM(camExtraMatrix, 0, 0.5f, 0.5f, 0f)
            // Rotate raw landscape sensor buffer into upright portrait inside the PiP card.
            // On Android, back sensor (90 deg) requires +90 deg UV rotation and front sensor (270 deg)
            // requires -90 deg UV rotation (which naturally preserves selfie mirroring for front cam).
            val rotAngle = when (camSensorOrientation % 360) {
                90 -> 90f
                270 -> -90f
                180 -> 180f
                else -> 0f
            }
            if (rotAngle != 0f) {
                Matrix.rotateM(camExtraMatrix, 0, rotAngle, 0f, 0f, 1f)
            }
            Matrix.scaleM(camExtraMatrix, 0, cropU, cropV, 1f)
            Matrix.translateM(camExtraMatrix, 0, -0.5f, -0.5f, 0f)

            Matrix.multiplyMM(camCombinedMatrix, 0, camStMatrix, 0, camExtraMatrix, 0)
            drawQuad(pipProgram, camTexId, mvpMatrix, camCombinedMatrix, isPip = true)
            GLES20.glDisable(GLES20.GL_BLEND)
        }

        EGLExt.eglPresentationTimeANDROID(eglDisplay, eglSurface, System.nanoTime())
        EGL14.eglSwapBuffers(eglDisplay, eglSurface)
    }

    private fun drawQuad(
        program: Int,
        texId: Int,
        mvp: FloatArray,
        texMatrix: FloatArray,
        isPip: Boolean,
    ) {
        GLES20.glUseProgram(program)
        val aPos = GLES20.glGetAttribLocation(program, "aPosition")
        val aTex = GLES20.glGetAttribLocation(program, "aTexCoord")
        val uMvp = GLES20.glGetUniformLocation(program, "uMvpMatrix")
        val uTex = GLES20.glGetUniformLocation(program, "uTexMatrix")
        val uSampler = GLES20.glGetUniformLocation(program, "sTexture")

        GLES20.glUniformMatrix4fv(uMvp, 1, false, mvp, 0)
        GLES20.glUniformMatrix4fv(uTex, 1, false, texMatrix, 0)

        GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texId)
        GLES20.glUniform1i(uSampler, 0)

        if (isPip) {
            val uAspect = GLES20.glGetUniformLocation(program, "uAspect")
            if (uAspect >= 0) GLES20.glUniform1f(uAspect, 0.78f)
        }

        quadBuffer.position(0)
        GLES20.glEnableVertexAttribArray(aPos)
        GLES20.glVertexAttribPointer(aPos, 2, GLES20.GL_FLOAT, false, 16, quadBuffer)

        quadBuffer.position(2)
        GLES20.glEnableVertexAttribArray(aTex)
        GLES20.glVertexAttribPointer(aTex, 2, GLES20.GL_FLOAT, false, 16, quadBuffer)

        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)

        GLES20.glDisableVertexAttribArray(aPos)
        GLES20.glDisableVertexAttribArray(aTex)
    }

    private fun releaseGlAndEgl() {
        try { screenInputSurface?.release() } catch (_: Exception) {}
        try { cameraInputSurface?.release() } catch (_: Exception) {}
        try { screenSurfaceTexture?.release() } catch (_: Exception) {}
        try { camSurfaceTexture?.release() } catch (_: Exception) {}
        screenInputSurface = null
        cameraInputSurface = null
        screenSurfaceTexture = null
        camSurfaceTexture = null

        if (screenProgram != 0) GLES20.glDeleteProgram(screenProgram)
        if (pipProgram != 0) GLES20.glDeleteProgram(pipProgram)
        screenProgram = 0
        pipProgram = 0

        if (screenTexId != 0 || camTexId != 0) {
            GLES20.glDeleteTextures(2, intArrayOf(screenTexId, camTexId), 0)
            screenTexId = 0
            camTexId = 0
        }

        if (eglDisplay != EGL14.EGL_NO_DISPLAY) {
            EGL14.eglMakeCurrent(eglDisplay, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            if (eglSurface != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(eglDisplay, eglSurface)
            if (eglContext != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(eglDisplay, eglContext)
            EGL14.eglTerminate(eglDisplay)
        }
        eglDisplay = EGL14.EGL_NO_DISPLAY
        eglContext = EGL14.EGL_NO_CONTEXT
        eglSurface = EGL14.EGL_NO_SURFACE
    }

    private fun buildProgram(vertSrc: String, fragSrc: String): Int {
        val vs = compileShader(GLES20.GL_VERTEX_SHADER, vertSrc)
        val fs = compileShader(GLES20.GL_FRAGMENT_SHADER, fragSrc)
        val prog = GLES20.glCreateProgram()
        GLES20.glAttachShader(prog, vs)
        GLES20.glAttachShader(prog, fs)
        GLES20.glLinkProgram(prog)
        val status = IntArray(1)
        GLES20.glGetProgramiv(prog, GLES20.GL_LINK_STATUS, status, 0)
        GLES20.glDeleteShader(vs)
        GLES20.glDeleteShader(fs)
        check(status[0] == GLES20.GL_TRUE) { "GL link error: ${GLES20.glGetProgramInfoLog(prog)}" }
        return prog
    }

    private fun compileShader(type: Int, src: String): Int {
        val shader = GLES20.glCreateShader(type)
        GLES20.glShaderSource(shader, src)
        GLES20.glCompileShader(shader)
        val status = IntArray(1)
        GLES20.glGetShaderiv(shader, GLES20.GL_COMPILE_STATUS, status, 0)
        check(status[0] == GLES20.GL_TRUE) { "GL shader compile error: ${GLES20.glGetShaderInfoLog(shader)}" }
        return shader
    }

    companion object {
        private const val EGL_RECORDABLE_ANDROID = 0x3142

        private const val VERTEX_SHADER = """
            uniform mat4 uMvpMatrix;
            uniform mat4 uTexMatrix;
            attribute vec4 aPosition;
            attribute vec4 aTexCoord;
            varying vec2 vTexCoord;
            varying vec2 vLocalUv;
            void main() {
                gl_Position = uMvpMatrix * aPosition;
                vTexCoord = (uTexMatrix * aTexCoord).xy;
                vLocalUv = aTexCoord.xy;
            }
        """

        private const val SCREEN_FRAGMENT_SHADER = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vTexCoord;
            uniform samplerExternalOES sTexture;
            void main() {
                gl_FragColor = texture2D(sTexture, vTexCoord);
            }
        """

        // Anti-aliased rounded-rectangle facecam card with a subtle emerald hairline frame.
        private const val PIP_FRAGMENT_SHADER = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vTexCoord;
            varying vec2 vLocalUv;
            uniform samplerExternalOES sTexture;
            uniform float uAspect;
            void main() {
                vec2 p = (vLocalUv - 0.5) * vec2(uAspect, 1.0);
                vec2 halfSize = vec2(uAspect * 0.5, 0.5) - vec2(0.085);
                vec2 q = abs(p) - halfSize;
                float dist = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - 0.085;
                float alpha = 1.0 - smoothstep(-0.008, 0.008, dist);
                if (alpha <= 0.01) discard;
                float borderMask = smoothstep(-0.022, -0.008, dist);
                vec4 camColor = texture2D(sTexture, vTexCoord);
                vec3 borderColor = vec3(0.063, 0.725, 0.506); // CamSpeak emerald #10B981
                vec3 finalRgb = mix(camColor.rgb, borderColor, borderMask * 0.85);
                gl_FragColor = vec4(finalRgb, alpha);
            }
        """
    }
}
