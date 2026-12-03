package com.camspeak.app.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.ExperimentalTextApi
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontVariation
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp
import com.camspeak.app.R

/**
 * Bundled Google Fonts (Plus Jakarta Sans + JetBrains Mono) using variable weight axes
 * so the Android app shares the exact typography and calm visual hierarchy of CamSpeak PC.
 */
@OptIn(ExperimentalTextApi::class)
val PlusJakartaSans = FontFamily(
    Font(
        resId = R.font.plus_jakarta_sans,
        weight = FontWeight.Normal,
        variationSettings = FontVariation.Settings(FontVariation.weight(400)),
    ),
    Font(
        resId = R.font.plus_jakarta_sans,
        weight = FontWeight.Medium,
        variationSettings = FontVariation.Settings(FontVariation.weight(500)),
    ),
    Font(
        resId = R.font.plus_jakarta_sans,
        weight = FontWeight.SemiBold,
        variationSettings = FontVariation.Settings(FontVariation.weight(600)),
    ),
    Font(
        resId = R.font.plus_jakarta_sans,
        weight = FontWeight.Bold,
        variationSettings = FontVariation.Settings(FontVariation.weight(700)),
    ),
)

@OptIn(ExperimentalTextApi::class)
val JetBrainsMono = FontFamily(
    Font(
        resId = R.font.jetbrains_mono,
        weight = FontWeight.Normal,
        variationSettings = FontVariation.Settings(FontVariation.weight(400)),
    ),
    Font(
        resId = R.font.jetbrains_mono,
        weight = FontWeight.Medium,
        variationSettings = FontVariation.Settings(FontVariation.weight(500)),
    ),
)

object CamSpeakPalette {
    val AccentLight = Color(0xFF059669)
    val AccentDark = Color(0xFF10B981)
    val WarnLight = Color(0xFFB45309)
    val WarnDark = Color(0xFFF59E0B)
    val DangerLight = Color(0xFFB91C1C)
    val DangerDark = Color(0xFFF87171)

    val LightBg = Color(0xFFF6F7F9)
    val LightSurface = Color(0xFFFFFFFF)
    val LightSubtle = Color(0xFFEEF1F4)
    val LightBorder = Color(0xFFE2E6EC)
    val LightInk = Color(0xFF11161C)
    val LightMuted = Color(0xFF5A6573)

    val DarkBg = Color(0xFF0E1216)
    val DarkSurface = Color(0xFF151B22)
    val DarkSubtle = Color(0xFF1C242D)
    val DarkBorder = Color(0xFF26313D)
    val DarkInk = Color(0xFFEEF2F6)
    val DarkMuted = Color(0xFF8E9BAA)
}

private val LightColors = lightColorScheme(
    primary = CamSpeakPalette.AccentLight,
    onPrimary = Color.White,
    background = CamSpeakPalette.LightBg,
    onBackground = CamSpeakPalette.LightInk,
    surface = CamSpeakPalette.LightSurface,
    onSurface = CamSpeakPalette.LightInk,
    surfaceVariant = CamSpeakPalette.LightSubtle,
    onSurfaceVariant = CamSpeakPalette.LightMuted,
    outline = CamSpeakPalette.LightBorder,
    error = CamSpeakPalette.DangerLight,
)

private val DarkColors = darkColorScheme(
    primary = CamSpeakPalette.AccentDark,
    onPrimary = Color(0xFF071912),
    background = CamSpeakPalette.DarkBg,
    onBackground = CamSpeakPalette.DarkInk,
    surface = CamSpeakPalette.DarkSurface,
    onSurface = CamSpeakPalette.DarkInk,
    surfaceVariant = CamSpeakPalette.DarkSubtle,
    onSurfaceVariant = CamSpeakPalette.DarkMuted,
    outline = CamSpeakPalette.DarkBorder,
    error = CamSpeakPalette.DangerDark,
)

private val CamSpeakTypography = Typography(
    titleMedium = TextStyle(
        fontFamily = PlusJakartaSans,
        fontWeight = FontWeight.SemiBold,
        fontSize = 16.sp,
        lineHeight = 22.sp,
    ),
    titleSmall = TextStyle(
        fontFamily = PlusJakartaSans,
        fontWeight = FontWeight.SemiBold,
        fontSize = 13.sp,
        lineHeight = 18.sp,
    ),
    bodyMedium = TextStyle(
        fontFamily = PlusJakartaSans,
        fontWeight = FontWeight.Normal,
        fontSize = 13.sp,
        lineHeight = 19.sp,
    ),
    bodySmall = TextStyle(
        fontFamily = PlusJakartaSans,
        fontWeight = FontWeight.Normal,
        fontSize = 12.sp,
        lineHeight = 17.sp,
    ),
    labelMedium = TextStyle(
        fontFamily = PlusJakartaSans,
        fontWeight = FontWeight.Medium,
        fontSize = 12.sp,
        lineHeight = 16.sp,
    ),
    labelSmall = TextStyle(
        fontFamily = JetBrainsMono,
        fontWeight = FontWeight.Medium,
        fontSize = 11.sp,
        lineHeight = 15.sp,
    ),
)

@Composable
fun CamSpeakTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    MaterialTheme(
        colorScheme = if (darkTheme) DarkColors else LightColors,
        typography = CamSpeakTypography,
        content = content,
    )
}
