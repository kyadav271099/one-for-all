package com.oneforall.oneforall.ui.components

import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.height
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/**
 * Zero-allocation flat progress bar that reads [progress] strictly inside the draw phase.
 *
 * - ZERO composition or layout invalidations on progress ticks.
 * - ZERO indeterminate infinite animations, shaders, rounded clip layers, or shadows.
 */
@Composable
fun FlatProgressBar(
  progress: () -> Float,
  modifier: Modifier = Modifier,
  height: Dp = 4.dp,
  color: Color = MaterialTheme.colorScheme.primary,
  trackColor: Color = MaterialTheme.colorScheme.surfaceContainerHighest,
) {
  Spacer(
    modifier =
      modifier
        .height(height)
        .drawBehind {
          drawRect(color = trackColor, size = size)
          val fraction = progress().coerceIn(0f, 1f)
          if (fraction > 0f) {
            drawRect(color = color, size = Size(size.width * fraction, size.height))
          }
        },
  )
}
