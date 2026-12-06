package com.camspeak.app.capture

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.view.Surface

/**
 * Universal, multi-tier H.264 hardware/software MediaCodec configurator for Android 8-16.
 *
 * Why progressive tiers are mandatory across Android OEMs:
 * Official Android docs explicitly warn that `KEY_PREPEND_HEADER_TO_SYNC_FRAMES` and
 * `KEY_LATENCY` throw `MediaCodec.CodecException` at `configure()` on many Qualcomm,
 * Samsung Exynos, MediaTek, and Xiaomi/Redmi hardware encoders. Trying optimal low-latency
 * keys first and progressively dropping optional keys — and finally falling back to an
 * explicit `MediaCodecList` scan (including software AVC) with codec-aligned dimensions —
 * prevents blank previews and failed screen shares across all Android chipsets.
 */
object VideoCodecHelper {
    data class ConfiguredEncoder(
        val codec: MediaCodec,
        val inputSurface: Surface,
        val width: Int,
        val height: Int,
        val codecName: String,
    )

    private data class FormatTier(
        val label: String,
        val includeHighProfile: Boolean,
        val includeVbr: Boolean,
        val includePrependHeaders: Boolean,
        val includeLowLatency: Boolean,
    )

    private val tiers = listOf(
        FormatTier("high-low-latency", includeHighProfile = true, includeVbr = true, includePrependHeaders = true, includeLowLatency = true),
        FormatTier("high-no-latency", includeHighProfile = true, includeVbr = true, includePrependHeaders = true, includeLowLatency = false),
        FormatTier("vbr-no-prepend", includeHighProfile = false, includeVbr = true, includePrependHeaders = false, includeLowLatency = false),
        FormatTier("minimal-baseline", includeHighProfile = false, includeVbr = false, includePrependHeaders = false, includeLowLatency = false),
    )

    fun createAndConfigureAvcEncoder(
        requestedWidth: Int,
        requestedHeight: Int,
        fps: Int,
        bitrateKbps: Int,
        callback: MediaCodec.Callback,
        callbackHandler: Handler?,
        preferHighProfile: Boolean = false,
        iFrameIntervalSec: Int = 1,
    ): ConfiguredEncoder {
        val safeFps = fps.coerceIn(15, 60)
        val safeBitrate = (bitrateKbps.coerceIn(800, 16000)) * 1000
        val safeIFrame = iFrameIntervalSec.coerceIn(1, 5)
        val baseW = (requestedWidth.coerceAtLeast(320) and 0xFFFE)
        val baseH = (requestedHeight.coerceAtLeast(240) and 0xFFFE)
        var lastError: Throwable? = null

        // If 1080p is requested, automatically keep a 720p fallback dimension so older budget
        // chipsets that cap hardware H.264 encode at 720p still start cleanly.
        val dimAttempts = if (baseW >= 1920 && baseH >= 1080) {
            listOf(Pair(baseW, baseH), Pair(1280, 720))
        } else {
            listOf(Pair(baseW, baseH))
        }

        // Build ordered candidate list: default platform encoder first, then all explicit
        // hardware AVC encoders, and finally software AVC encoders (c2.android.avc.encoder / OMX.google).
        val candidates = collectAvcEncoderCandidates()

        // 1. Try default platform encoder via createEncoderByType across progressive format tiers.
        for ((tryW, tryH) in dimAttempts) {
            val tryBitrate = if (tryW < baseW) (safeBitrate * 6 / 10).coerceAtLeast(2_500_000) else safeBitrate
            for (tier in tiers) {
                var codec: MediaCodec? = null
                var surface: Surface? = null
                try {
                    codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
                    val (alignedW, alignedH) = alignSizeForCodec(codec.codecInfo, tryW, tryH)
                    val fmt = buildFormat(
                        w = alignedW,
                        h = alignedH,
                        fps = safeFps,
                        bitrateBps = tryBitrate,
                        iFrameIntervalSec = safeIFrame,
                        preferHighProfile = preferHighProfile,
                        tier = tier,
                    )
                    codec.setCallback(callback, callbackHandler)
                    codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                    surface = codec.createInputSurface()
                    codec.start()
                    return ConfiguredEncoder(
                        codec = codec,
                        inputSurface = surface,
                        width = alignedW,
                        height = alignedH,
                        codecName = "${codec.name} (${tier.label})",
                    )
                } catch (t: Throwable) {
                    lastError = t
                    try { surface?.release() } catch (_: Exception) {}
                    try { codec?.release() } catch (_: Exception) {}
                }
            }
        }

        // 2. Try every concrete AVC encoder in MediaCodecList (hardware first, then software fallback).
        for ((tryW, tryH) in dimAttempts) {
            val tryBitrate = if (tryW < baseW) (safeBitrate * 6 / 10).coerceAtLeast(2_500_000) else safeBitrate
            for (info in candidates) {
                val (alignedW, alignedH) = alignSizeForCodec(info, tryW, tryH)
                for (tier in listOf(tiers[2], tiers[3])) {
                    var codec: MediaCodec? = null
                    var surface: Surface? = null
                    try {
                        codec = MediaCodec.createByCodecName(info.name)
                        val fmt = buildFormat(
                            w = alignedW,
                            h = alignedH,
                            fps = safeFps,
                            bitrateBps = tryBitrate,
                            iFrameIntervalSec = safeIFrame,
                            preferHighProfile = false,
                            tier = tier,
                        )
                        codec.setCallback(callback, callbackHandler)
                        codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                        surface = codec.createInputSurface()
                        codec.start()
                        return ConfiguredEncoder(
                            codec = codec,
                            inputSurface = surface,
                            width = alignedW,
                            height = alignedH,
                            codecName = "${info.name} (${tier.label})",
                        )
                    } catch (t: Throwable) {
                        lastError = t
                        try { surface?.release() } catch (_: Exception) {}
                        try { codec?.release() } catch (_: Exception) {}
                    }
                }
            }
        }

        throw RuntimeException(
            "No compatible H.264 encoder accepted ${baseW}x${baseH}@${safeFps}fps: ${lastError?.message ?: "unknown"}",
            lastError,
        )
    }

    /**
     * Ensures IDR keyframes always carry Annex-B SPS/PPS headers even on hardware/software
     * encoders that rejected `KEY_PREPEND_HEADER_TO_SYNC_FRAMES`.
     */
    fun ensureSpsPpsOnKeyframe(frame: ByteArray, isKey: Boolean, cachedSpsPps: ByteArray?): ByteArray {
        if (!isKey || cachedSpsPps == null || cachedSpsPps.isEmpty()) return frame
        if (containsSpsNal(frame)) return frame
        val combined = ByteArray(cachedSpsPps.size + frame.size)
        System.arraycopy(cachedSpsPps, 0, combined, 0, cachedSpsPps.size)
        System.arraycopy(frame, 0, combined, cachedSpsPps.size, frame.size)
        return combined
    }

    private fun containsSpsNal(data: ByteArray): Boolean {
        val limit = (data.size - 4).coerceAtMost(96)
        var i = 0
        while (i < limit) {
            if (data[i].toInt() == 0 && data[i + 1].toInt() == 0) {
                val nalOffset = when {
                    data[i + 2].toInt() == 1 -> i + 3
                    data[i + 2].toInt() == 0 && i + 3 < data.size && data[i + 3].toInt() == 1 -> i + 4
                    else -> -1
                }
                if (nalOffset in 0 until data.size) {
                    val nalType = data[nalOffset].toInt() and 0x1F
                    if (nalType == 7) return true
                    i = nalOffset
                    continue
                }
            }
            i += 1
        }
        return false
    }

    private fun buildFormat(
        w: Int,
        h: Int,
        fps: Int,
        bitrateBps: Int,
        iFrameIntervalSec: Int,
        preferHighProfile: Boolean,
        tier: FormatTier,
    ): MediaFormat {
        return MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, iFrameIntervalSec)
            if (preferHighProfile && tier.includeHighProfile) {
                // H.264 High Profile uses 8x8 DCT + CABAC, keeping small UI text and screen edges
                // significantly sharper than Baseline/Main at the same hardware encoder cost.
                setInteger(MediaFormat.KEY_PROFILE, MediaCodecInfo.CodecProfileLevel.AVCProfileHigh)
                setInteger(MediaFormat.KEY_LEVEL, MediaCodecInfo.CodecProfileLevel.AVCLevel41)
            }
            if (tier.includeVbr) {
                setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
            }
            if (tier.includePrependHeaders && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1)
            }
            if (tier.includeLowLatency && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LATENCY, 1)
            }
        }
    }

    private fun collectAvcEncoderCandidates(): List<MediaCodecInfo> {
        val list = try {
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.toList()
        } catch (_: Exception) {
            emptyList()
        }
        val encoders = list.filter { info ->
            if (!info.isEncoder) return@filter false
            val supportsAvc = info.supportedTypes.any { it.equals(MediaFormat.MIMETYPE_VIDEO_AVC, ignoreCase = true) }
            if (!supportsAvc) return@filter false
            try {
                val caps = info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
                caps.colorFormats.contains(MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            } catch (_: Exception) {
                true
            }
        }
        // Prefer hardware-accelerated encoders first, then software encoders as safety net.
        return encoders.sortedBy { info ->
            val name = info.name.lowercase()
            val isSoft = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                info.isSoftwareOnly
            } else {
                name.startsWith("omx.google.") || name.startsWith("c2.android.")
            }
            if (isSoft) 1 else 0
        }
    }

    private fun alignSizeForCodec(info: MediaCodecInfo, w: Int, h: Int): Pair<Int, Int> {
        return try {
            val vCaps = info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).videoCapabilities
                ?: return Pair(w, h)
            val wAlign = vCaps.widthAlignment.coerceAtLeast(2)
            val hAlign = vCaps.heightAlignment.coerceAtLeast(2)
            var outW = ((w / wAlign) * wAlign).coerceIn(vCaps.supportedWidths.lower, vCaps.supportedWidths.upper)
            var outH = ((h / hAlign) * hAlign).coerceIn(vCaps.supportedHeights.lower, vCaps.supportedHeights.upper)
            if (!vCaps.isSizeSupported(outW, outH)) {
                outW = ((1280 / wAlign) * wAlign).coerceIn(vCaps.supportedWidths.lower, vCaps.supportedWidths.upper)
                outH = ((720 / hAlign) * hAlign).coerceIn(vCaps.supportedHeights.lower, vCaps.supportedHeights.upper)
            }
            if (!vCaps.isSizeSupported(outW, outH)) {
                outW = ((640 / wAlign) * wAlign).coerceIn(vCaps.supportedWidths.lower, vCaps.supportedWidths.upper)
                outH = ((480 / hAlign) * hAlign).coerceIn(vCaps.supportedHeights.lower, vCaps.supportedHeights.upper)
            }
            Pair(outW, outH)
        } catch (_: Exception) {
            Pair(w, h)
        }
    }
}
