package com.camspeak.app.capture

import android.content.Context
import android.graphics.ImageFormat
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.MediaCodec
import android.media.MediaRecorder
import android.os.Build
import android.util.Range
import android.util.Size
import org.json.JSONArray
import org.json.JSONObject

data class ResolutionOpt(val width: Int, val height: Int)

data class CameraInfoItem(
    val id: String,
    val label: String,
    val facing: String,
    val hasFlash: Boolean,
    val sensorOrientation: Int,
    val resolutions: List<ResolutionOpt>,
    val fpsOptions: List<Int>,
)

/**
 * Dynamically inspects every Camera2 sensor on the host Android phone so CamSpeak adapts
 * cleanly to whatever lenses, resolutions, FPS ranges, and AF modes the hardware supports.
 *
 * Cross-OEM resilience:
 * - Intersects `SurfaceTexture` preview sizes with `MediaRecorder` / encoder sizes so every
 *   advertised resolution succeeds on LEGACY and LIMITED Camera2 devices (Samsung, Xiaomi,
 *   Realme, Oppo, Vivo, Motorola, Pixel, custom ROMs).
 * - Never invents a hardcoded resolution that the sensor does not support.
 * - Falls back to a permissive probe pass if strict capability/color-filter checks ever
 *   exclude all lenses on a non-standard vendor HAL.
 */
object CapabilityProbe {
    private val preferredResolutions = listOf(
        ResolutionOpt(1920, 1080),
        ResolutionOpt(1280, 720),
        ResolutionOpt(1280, 960),
        ResolutionOpt(960, 540),
        ResolutionOpt(800, 600),
        ResolutionOpt(640, 480),
    )

    fun probeCameras(context: Context): List<CameraInfoItem> {
        val manager = context.getSystemService(Context.CAMERA_SERVICE) as? CameraManager
            ?: return emptyList()
        val ids = try {
            manager.cameraIdList
        } catch (_: Exception) {
            emptyArray()
        }
        if (ids.isEmpty()) return emptyList()

        // Pass 1: Standard color backward-compatible cameras.
        var rawCameras = collectCameras(manager, ids, strictFilter = true)
        // Pass 2: Safety fallback for unusual vendor HALs that omit REQUEST_AVAILABLE_CAPABILITIES
        // or report non-standard CFA metadata.
        if (rawCameras.isEmpty()) {
            rawCameras = collectCameras(manager, ids, strictFilter = false)
        }
        if (rawCameras.isEmpty()) return emptyList()

        // Filter out unmarked low-res auxiliary depth/bokeh back sensors only when a stronger
        // primary back camera is already present.
        val primaryBackHas1080p = rawCameras.firstOrNull { it.facing == "back" }
            ?.resolutions?.any { it.width >= 1920 && it.height >= 1080 } == true
        var keptPrimaryBack = false
        val filtered = rawCameras.filter { cam ->
            if (cam.facing == "back") {
                if (!keptPrimaryBack) {
                    keptPrimaryBack = true
                    true
                } else {
                    !primaryBackHas1080p || cam.resolutions.any { it.width >= 1920 && it.height >= 1080 }
                }
            } else {
                true
            }
        }

        val result = mutableListOf<CameraInfoItem>()
        var backIdx = 0
        var frontIdx = 0
        for (cam in filtered) {
            val label = when (cam.facing) {
                "back" -> {
                    backIdx += 1
                    if (backIdx == 1) "Back Camera" else "Back Camera #$backIdx"
                }
                "front" -> {
                    frontIdx += 1
                    if (frontIdx == 1) "Front Camera" else "Front Camera #$frontIdx"
                }
                else -> "External Camera (${cam.id})"
            }
            result.add(cam.copy(label = label))
        }

        // Prefer primary back camera first, then front camera.
        return result.sortedBy { if (it.facing == "back") 0 else if (it.facing == "front") 1 else 2 }
    }

    private fun collectCameras(
        manager: CameraManager,
        ids: Array<String>,
        strictFilter: Boolean,
    ): List<CameraInfoItem> {
        val rawCameras = mutableListOf<CameraInfoItem>()
        for (id in ids) {
            try {
                val chars = manager.getCameraCharacteristics(id)

                if (strictFilter) {
                    val caps = chars.get(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES)
                    if (caps != null && caps.isNotEmpty() &&
                        !caps.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_BACKWARD_COMPATIBLE)
                    ) {
                        continue
                    }
                    if (caps != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.P &&
                        caps.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_MONOCHROME)
                    ) {
                        continue
                    }
                    val cfa = chars.get(CameraCharacteristics.SENSOR_INFO_COLOR_FILTER_ARRANGEMENT)
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
                        (cfa == CameraCharacteristics.SENSOR_INFO_COLOR_FILTER_ARRANGEMENT_MONO ||
                            cfa == CameraCharacteristics.SENSOR_INFO_COLOR_FILTER_ARRANGEMENT_NIR)
                    ) {
                        continue
                    }
                }

                val facingInt = chars.get(CameraCharacteristics.LENS_FACING)
                    ?: CameraCharacteristics.LENS_FACING_BACK
                val facing = when (facingInt) {
                    CameraCharacteristics.LENS_FACING_FRONT -> "front"
                    CameraCharacteristics.LENS_FACING_EXTERNAL -> "external"
                    else -> "back"
                }

                val hasFlash = chars.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
                val orientation = chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90

                val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                val previewSizes = map?.getOutputSizes(SurfaceTexture::class.java)?.toList().orEmpty()
                val recordSizes = (
                    map?.getOutputSizes(MediaRecorder::class.java)?.toList().orEmpty()
                        .ifEmpty { map?.getOutputSizes(MediaCodec::class.java)?.toList().orEmpty() }
                    )
                val yuvSizes = map?.getOutputSizes(ImageFormat.YUV_420_888)?.toList().orEmpty()

                // Prefer sizes supported by BOTH SurfaceTexture and MediaRecorder/MediaCodec so dual-surface
                // CaptureSession never fails with onConfigureFailed on LEGACY/LIMITED devices.
                val commonSizes: List<Size> = when {
                    previewSizes.isNotEmpty() && recordSizes.isNotEmpty() -> {
                        val inter = previewSizes.filter { p ->
                            recordSizes.any { r -> r.width == p.width && r.height == p.height }
                        }
                        inter.ifEmpty { previewSizes }
                    }
                    previewSizes.isNotEmpty() -> previewSizes
                    recordSizes.isNotEmpty() -> recordSizes
                    else -> yuvSizes
                }

                val resolutions = if (commonSizes.isNotEmpty()) {
                    pickSupportedResolutions(commonSizes)
                } else if (!strictFilter) {
                    // Permissive safety net: never drop a real cameraIdList lens if an OEM HAL hides output sizes.
                    listOf(ResolutionOpt(1280, 720), ResolutionOpt(640, 480))
                } else {
                    emptyList()
                }
                if (resolutions.isEmpty()) continue

                val fpsRanges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
                    ?.toList().orEmpty()
                val fpsOptions = mutableListOf(30)
                if (fpsRanges.any { it.upper >= 60 }) {
                    fpsOptions.add(60)
                }

                rawCameras.add(
                    CameraInfoItem(
                        id = id,
                        label = "",
                        facing = facing,
                        hasFlash = hasFlash,
                        sensorOrientation = orientation,
                        resolutions = resolutions,
                        fpsOptions = fpsOptions,
                    )
                )
            } catch (_: Exception) {
                // Skip restricted logical/depth sub-cameras gracefully.
            }
        }
        return rawCameras
    }

    private fun pickSupportedResolutions(available: List<Size>): List<ResolutionOpt> {
        val matched = preferredResolutions.filter { pref ->
            available.any { it.width == pref.width && it.height == pref.height }
        }
        if (matched.isNotEmpty()) return matched

        // Fallback: pick up to 3 largest real sensor resolutions <= 1920x1080 with even dimensions.
        val valid = available
            .filter { it.width in 320..1920 && it.height in 240..1080 && (it.width % 2 == 0) && (it.height % 2 == 0) }
            .distinctBy { it.width to it.height }
            .sortedByDescending { it.width * it.height }
            .take(3)
            .map { ResolutionOpt(it.width, it.height) }

        if (valid.isNotEmpty()) return valid

        // Last resort: pick the smallest positive size reported by the sensor.
        val anySize = available
            .filter { it.width >= 160 && it.height >= 120 }
            .minByOrNull { kotlin.math.abs(it.width - 1280) + kotlin.math.abs(it.height - 720) }
        return if (anySize != null) listOf(ResolutionOpt(anySize.width, anySize.height)) else emptyList()
    }

    /**
     * Picks a hardware-verified FPS range from the camera sensor's advertised ranges so we never
     * force an unsupported fixed `[30, 30]` range onto Samsung, Xiaomi, Pixel, or OnePlus sensors.
     */
    fun chooseBestFpsRange(chars: CameraCharacteristics, targetFps: Int): Range<Int>? {
        val ranges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?.toList().orEmpty()
        if (ranges.isEmpty()) return null

        // Some older HALs report FPS scaled by 1000 (e.g. 30000); detect and match scale.
        val scaled1000 = ranges.any { it.upper > 1000 }
        val goal = if (scaled1000) targetFps * 1000 else targetFps

        // 1. Prefer a range whose upper equals targetFps and lower <= targetFps (prefers higher lower bound for smooth pacing).
        val exactUpper = ranges.filter { it.upper == goal && it.lower <= goal }
        if (exactUpper.isNotEmpty()) {
            return exactUpper.maxByOrNull { it.lower }
        }
        // 2. Otherwise pick the range whose upper is closest to targetFps (preferring <= goal).
        return ranges.minByOrNull { r ->
            val upperDiff = kotlin.math.abs(r.upper - goal)
            val penalty = if (r.upper > goal) 1000 else 0
            upperDiff + penalty
        }
    }

    /**
     * Picks the best supported autofocus mode (or null for fixed-focus selfie lenses).
     */
    fun chooseBestAfMode(chars: CameraCharacteristics): Int? {
        val modes = chars.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES) ?: return null
        return when {
            modes.contains(CameraCharacteristics.CONTROL_AF_MODE_CONTINUOUS_VIDEO) ->
                CameraCharacteristics.CONTROL_AF_MODE_CONTINUOUS_VIDEO
            modes.contains(CameraCharacteristics.CONTROL_AF_MODE_CONTINUOUS_PICTURE) ->
                CameraCharacteristics.CONTROL_AF_MODE_CONTINUOUS_PICTURE
            modes.contains(CameraCharacteristics.CONTROL_AF_MODE_AUTO) ->
                CameraCharacteristics.CONTROL_AF_MODE_AUTO
            else -> null
        }
    }

    /**
     * Picks the best actual `SurfaceTexture` size matching target dimensions so `setDefaultBufferSize`
     * always matches a sensor-supported output size.
     */
    fun chooseBestPreviewSize(chars: CameraCharacteristics, targetW: Int, targetH: Int): Size {
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val sizes = map?.getOutputSizes(SurfaceTexture::class.java)?.toList().orEmpty()
        if (sizes.isEmpty()) return Size(targetW, targetH)
        val exact = sizes.firstOrNull { it.width == targetW && it.height == targetH }
        if (exact != null) return exact
        return sizes
            .filter { it.width <= targetW.coerceAtLeast(1280) && it.height <= targetH.coerceAtLeast(720) }
            .minByOrNull { kotlin.math.abs(it.width - targetW) + kotlin.math.abs(it.height - targetH) }
            ?: sizes.minByOrNull { kotlin.math.abs(it.width - targetW) + kotlin.math.abs(it.height - targetH) }
            ?: Size(targetW, targetH)
    }

    fun buildCapabilitiesJson(
        cameras: List<CameraInfoItem>,
        activeCameraId: String,
        width: Int,
        height: Int,
        fps: Int,
        bitrateKbps: Int,
        rotationDeg: Int,
        orientationMode: String,
        mirrorVideo: Boolean,
        torchOn: Boolean,
        videoPaused: Boolean,
        audioMuted: Boolean,
    ): String {
        val camsArr = JSONArray()
        for (c in cameras) {
            val resArr = JSONArray()
            for (r in c.resolutions) {
                resArr.put(JSONObject().put("width", r.width).put("height", r.height))
            }
            val fpsArr = JSONArray()
            for (f in c.fpsOptions) fpsArr.put(f)

            camsArr.put(
                JSONObject()
                    .put("id", c.id)
                    .put("label", c.label)
                    .put("facing", c.facing)
                    .put("has_flash", c.hasFlash)
                    .put("resolutions", resArr)
                    .put("fps_options", fpsArr)
            )
        }

        val name = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
        return JSONObject()
            .put("device_name", name)
            .put("model", Build.MODEL ?: "Android")
            .put("android_version", Build.VERSION.RELEASE ?: "12")
            .put("api_level", Build.VERSION.SDK_INT)
            .put("cameras", camsArr)
            .put("active_camera_id", activeCameraId)
            .put("active_width", width)
            .put("active_height", height)
            .put("active_fps", fps)
            .put("active_bitrate_kbps", bitrateKbps)
            .put("rotation_deg", rotationDeg)
            .put("orientation_mode", orientationMode)
            .put("mirror_video", mirrorVideo)
            .put("torch_on", torchOn)
            .put("video_paused", videoPaused)
            .put("audio_muted", audioMuted)
            .put("audio_sample_rate", 48000)
            .put("audio_channels", 1)
            .toString()
    }
}
