package com.oneforall.oneforall.ui.theme

import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/**
 * Compact spacing & chrome dimension tokens for Material 3 Expressive high-density layouts.
 */
@Immutable
data class OneForAllSpacing(
  val topBarHeight: Dp = 50.dp,
  val bottomBarHeight: Dp = 56.dp,
  val screenHorizontal: Dp = 12.dp,
  val cardPadding: Dp = 12.dp,
  val itemGap: Dp = 8.dp,
  val sectionGap: Dp = 16.dp,
  val chipGap: Dp = 8.dp,
)

val LocalOneForAllSpacing = staticCompositionLocalOf { OneForAllSpacing() }

val OneForAllShapes =
  Shapes(
    extraSmall = RoundedCornerShape(8.dp),
    small = RoundedCornerShape(12.dp),
    medium = RoundedCornerShape(16.dp),
    large = RoundedCornerShape(22.dp),
    extraLarge = RoundedCornerShape(28.dp),
  )

private val DarkColorScheme =
  darkColorScheme(
    primary = LuminousCyan,
    onPrimary = MidnightSlate,
    primaryContainer = Color(0xFF0E3A4A),
    onPrimaryContainer = Color(0xFFCFFAFE),
    secondary = ElectricIndigo,
    onSecondary = MidnightSlate,
    secondaryContainer = Color(0xFF272459),
    onSecondaryContainer = Color(0xFFE0E7FF),
    tertiary = VividMint,
    onTertiary = MidnightSlate,
    tertiaryContainer = Color(0xFF064E3B),
    onTertiaryContainer = Color(0xFFD1FAE5),
    background = MidnightSlate,
    onBackground = Color(0xFFF1F5F9),
    surface = DeepSurface,
    onSurface = Color(0xFFF1F5F9),
    surfaceVariant = ElevatedSurface,
    onSurfaceVariant = Color(0xFFCBD5E1),
    surfaceContainerLow = Color(0xFF131D2E),
    surfaceContainer = DeepSurface,
    surfaceContainerHigh = ElevatedSurface,
    outline = Color(0xFF475569),
    outlineVariant = Color(0xFF334155),
  )

private val LightColorScheme =
  lightColorScheme(
    primary = DeepCyan,
    onPrimary = Color.White,
    primaryContainer = Color(0xFFCFFAFE),
    onPrimaryContainer = Color(0xFF083344),
    secondary = DeepIndigo,
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFE0E7FF),
    onSecondaryContainer = Color(0xFF1E1B4B),
    tertiary = Color(0xFF059669),
    onTertiary = Color.White,
    tertiaryContainer = Color(0xFFD1FAE5),
    onTertiaryContainer = Color(0xFF022C22),
    background = LightCanvas,
    onBackground = MidnightSlate,
    surface = LightSurface,
    onSurface = MidnightSlate,
    surfaceVariant = Color(0xFFE2E8F0),
    onSurfaceVariant = Color(0xFF334155),
    surfaceContainerLow = Color(0xFFF1F5F9),
    surfaceContainer = Color(0xFFEFF4F9),
    surfaceContainerHigh = Color(0xFFE2E8F0),
    outline = Color(0xFF94A3B8),
    outlineVariant = Color(0xFFCBD5E1),
  )

@Composable
fun OneForAllTheme(
  darkTheme: Boolean = isSystemInDarkTheme(),
  dynamicColor: Boolean = true,
  content: @Composable () -> Unit,
) {
  val context = LocalContext.current
  val colorScheme =
    remember(context, darkTheme, dynamicColor) {
      when {
        dynamicColor && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S -> {
          if (darkTheme) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        }
        darkTheme -> DarkColorScheme
        else -> LightColorScheme
      }
    }

  CompositionLocalProvider(LocalOneForAllSpacing provides OneForAllSpacing()) {
    MaterialTheme(
      colorScheme = colorScheme,
      typography = OneForAllTypography,
      shapes = OneForAllShapes,
      content = content,
    )
  }
}
