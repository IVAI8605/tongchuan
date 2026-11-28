package com.tongchuan.ui.theme

import androidx.compose.ui.graphics.Color

/**
 * 2026-11-28 v1.5.0 视觉收敛：
 * - 去掉原来的蓝灰色 surface（#F6FAFE / #EDF3FB），改成暖白底 + 白色卡片；
 * - 品牌墨绿仍是唯一主色，容器色降饱和，避免整屏「浅蓝卡片」的廉价感；
 * - 深色模式同步换成墨绿灰，不再带蓝调。
 */

// ---- seed ----
private val SeedGreen = Color(0xFF1F6F5C)

// ---- 浅色 ----
val md_light_primary = SeedGreen
val md_light_onPrimary = Color(0xFFFFFFFF)
val md_light_primaryContainer = Color(0xFFD6EDE3)
val md_light_onPrimaryContainer = Color(0xFF083328)
val md_light_secondary = Color(0xFF52655C)
val md_light_onSecondary = Color(0xFFFFFFFF)
val md_light_secondaryContainer = Color(0xFFE2ECE5)
val md_light_onSecondaryContainer = Color(0xFF16241E)
val md_light_tertiary = Color(0xFF7A5900)
val md_light_onTertiary = Color(0xFFFFFFFF)
val md_light_tertiaryContainer = Color(0xFFF5E3B8)
val md_light_onTertiaryContainer = Color(0xFF261A00)
val md_light_error = Color(0xFFB3261E)
val md_light_onError = Color(0xFFFFFFFF)
val md_light_errorContainer = Color(0xFFF9DEDC)
val md_light_onErrorContainer = Color(0xFF410E0B)
val md_light_background = Color(0xFFF5F6F3)
val md_light_onBackground = Color(0xFF18201C)
val md_light_surface = Color(0xFFFFFFFF)
val md_light_onSurface = Color(0xFF18201C)
val md_light_surfaceVariant = Color(0xFFE7ECE7)
val md_light_onSurfaceVariant = Color(0xFF4B5650)
val md_light_outline = Color(0xFF768079)
val md_light_surfaceContainerLowest = Color(0xFFFFFFFF)
val md_light_surfaceContainerLow = Color(0xFFFBFCFA)
val md_light_surfaceContainer = Color(0xFFF1F4F0)
val md_light_surfaceContainerHigh = Color(0xFFE9EDE9)
val md_light_surfaceContainerHighest = Color(0xFFE1E7E1)
val md_light_inverseSurface = Color(0xFF2C3230)
val md_light_inverseOnSurface = Color(0xFFF0F2EF)
val md_light_inversePrimary = Color(0xFF85D6BE)

// ---- 深色 ----
val md_dark_primary = Color(0xFF85D6BE)
val md_dark_onPrimary = Color(0xFF00382C)
val md_dark_primaryContainer = Color(0xFF005141)
val md_dark_onPrimaryContainer = Color(0xFFD6EDE3)
val md_dark_secondary = Color(0xFFB3CCBE)
val md_dark_onSecondary = Color(0xFF1F352B)
val md_dark_secondaryContainer = Color(0xFF354B41)
val md_dark_onSecondaryContainer = Color(0xFFCCE8DA)
val md_dark_tertiary = Color(0xFFE4C275)
val md_dark_onTertiary = Color(0xFF402D00)
val md_dark_tertiaryContainer = Color(0xFF5C4200)
val md_dark_onTertiaryContainer = Color(0xFFFFDF9E)
val md_dark_error = Color(0xFFF2B8B5)
val md_dark_onError = Color(0xFF601410)
val md_dark_errorContainer = Color(0xFF8C1D18)
val md_dark_onErrorContainer = Color(0xFFF9DEDC)
val md_dark_background = Color(0xFF111512)
val md_dark_onBackground = Color(0xFFE1E3DF)
val md_dark_surface = Color(0xFF151A17)
val md_dark_onSurface = Color(0xFFE1E3DF)
val md_dark_surfaceVariant = Color(0xFF3F4842)
val md_dark_onSurfaceVariant = Color(0xFFC1C9C0)
val md_dark_outline = Color(0xFF8B938B)
val md_dark_surfaceContainerLowest = Color(0xFF0B0F0C)
val md_dark_surfaceContainerLow = Color(0xFF161B18)
val md_dark_surfaceContainer = Color(0xFF1B211D)
val md_dark_surfaceContainerHigh = Color(0xFF252B27)
val md_dark_surfaceContainerHighest = Color(0xFF303630)
val md_dark_inverseSurface = Color(0xFFE1E3DF)
val md_dark_inverseOnSurface = Color(0xFF2C3230)
val md_dark_inversePrimary = SeedGreen

/** 成功 / 警告两个 M3 之外的语义槽，保留重构前的色相。 */
data class ExtendedColors(
    val success: Color,
    val onSuccess: Color,
    val successContainer: Color,
    val onSuccessContainer: Color,
    val warning: Color,
    val onWarning: Color,
    val warningContainer: Color,
    val onWarningContainer: Color,
)

val LightExtendedColors = ExtendedColors(
    success = Color(0xFF2E7D32),
    onSuccess = Color(0xFFFFFFFF),
    successContainer = Color(0xFFD9EFD9),
    onSuccessContainer = Color(0xFF0A2A0D),
    warning = Color(0xFF9A5B23),
    onWarning = Color(0xFFFFFFFF),
    warningContainer = Color(0xFFF5DFC9),
    onWarningContainer = Color(0xFF331B00),
)

val DarkExtendedColors = ExtendedColors(
    success = Color(0xFF86C98A),
    onSuccess = Color(0xFF00390F),
    successContainer = Color(0xFF1E5B25),
    onSuccessContainer = Color(0xFFA8E6A8),
    warning = Color(0xFFF0B47A),
    onWarning = Color(0xFF4A2A00),
    warningContainer = Color(0xFF6B4200),
    onWarningContainer = Color(0xFFFFD9B0),
)
