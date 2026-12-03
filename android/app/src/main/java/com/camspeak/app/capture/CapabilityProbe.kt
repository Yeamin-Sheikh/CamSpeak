package com.camspeak.app.capture

import android.content.Context
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.os.Build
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
 * cleanly to whatever lenses, resolutions, and frame rates the user's hardware actually supports.
 */
object CapabilityProbe {
    private val preferredResolutions = listOf(
        ResolutionOpt(1920, 1080),
        ResolutionOpt(1280, 720),
        ResolutionOpt(960, 540),
        ResolutionOpt(640, 480),
    )

    fun probeCameras(context: Context): List<CameraInfoItem> {
        val manager = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val result = mutableListOf<CameraInfoItem>()
        var backIdx = 0
        var frontIdx = 0

        val ids = try {
            manager.cameraIdList
        } catch (_: Exception) {
            emptyArray()
        }

        val rawCameras = mutableListOf<CameraInfoItem>()

        for (id in ids) {
            try {
                val chars = manager.getCameraCharacteristics(id)

                // Skip depth-only and monochrome auxiliary sensors (common bokeh/macro helpers on Android
                // that output black-and-white frames instead of a real color webcam feed).
                val caps = chars.get(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES) ?: IntArray(0)
                if (!caps.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_BACKWARD_COMPATIBLE)) {
                    continue
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P &&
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
                val availableSizes = map?.getOutputSizes(SurfaceTexture::class.java)?.toList().orEmpty()
                if (availableSizes.isEmpty()) continue

                val resolutions = preferredResolutions.filter { pref ->
                    availableSizes.any { it.width == pref.width && it.height == pref.height }
                }.ifEmpty {
                    // Fallback: pick largest standard <= 1920x1080 even-dimension size
                    val best = availableSizes
                        .filter { it.width <= 1920 && it.height <= 1080 && it.width % 16 == 0 && it.height % 8 == 0 }
                        .maxByOrNull { it.width * it.height }
                    if (best != null) listOf(ResolutionOpt(best.width, best.height))
                    else listOf(ResolutionOpt(1280, 720))
                }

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

        // Filter out unmarked low-res auxiliary depth/bokeh back sensors (e.g. 2MP monochrome helpers
        // that omit the Camera2 MONOCHROME flag on MediaTek/Unisoc phones and max out below 1080p
        // when the primary back camera supports 1080p).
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
