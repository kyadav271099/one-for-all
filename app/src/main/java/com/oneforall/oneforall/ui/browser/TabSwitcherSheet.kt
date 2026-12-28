package com.oneforall.oneforall.ui.browser

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.Public
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.SwipeToDismissBox
import androidx.compose.material3.SwipeToDismissBoxValue
import androidx.compose.material3.Text
import androidx.compose.material3.rememberSwipeToDismissBoxState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import com.oneforall.oneforall.R
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * Pure in-window multi-tab switcher sheet with horizontal Compose [SwipeToDismissBox] tab removal
 * and one-tap New Tab creation. Eliminates `android.app.Dialog` window creation lag.
 */
@Composable
fun TabSwitcherSheet(
  tabs: List<BrowserTabState>,
  activeTabId: String?,
  onDismiss: () -> Unit,
  onSelectTab: (String) -> Unit,
  onCloseTab: (String) -> Unit,
  onNewTab: () -> Unit,
) {
  val coroutineScope = rememberCoroutineScope()
  var sheetVisible by remember { mutableStateOf(false) }
  var isDismissing by remember { mutableStateOf(false) }

  LaunchedEffect(Unit) { sheetVisible = true }

  val latestOnDismiss by rememberUpdatedState(onDismiss)
  val dismissWithAnimation: () -> Unit =
    remember(coroutineScope) {
      {
        if (!isDismissing) {
          isDismissing = true
          sheetVisible = false
          coroutineScope.launch {
            delay(170L)
            latestOnDismiss()
          }
        }
      }
    }

  BackHandler(enabled = sheetVisible && !isDismissing) {
    dismissWithAnimation()
  }

  Box(
    modifier =
      Modifier.fillMaxSize()
        .zIndex(3f)
        .testTag("tab_switcher_sheet"),
    contentAlignment = Alignment.BottomCenter,
  ) {
    AnimatedVisibility(
      visible = sheetVisible,
      enter = fadeIn(animationSpec = tween(160, easing = FastOutSlowInEasing)),
      exit = fadeOut(animationSpec = tween(150, easing = FastOutSlowInEasing)),
    ) {
      Box(
        modifier =
          Modifier.fillMaxSize()
            .background(Color.Black.copy(alpha = 0.44f))
            .clickable(
              interactionSource = remember { MutableInteractionSource() },
              indication = null,
              onClick = dismissWithAnimation,
            ),
      )
    }

    AnimatedVisibility(
      visible = sheetVisible,
      enter =
        slideInVertically(
          animationSpec = tween(180, easing = FastOutSlowInEasing),
          initialOffsetY = { it / 2 },
        ) + fadeIn(animationSpec = tween(140, easing = FastOutSlowInEasing)),
      exit =
        slideOutVertically(
          animationSpec = tween(160, easing = FastOutSlowInEasing),
          targetOffsetY = { it },
        ) + fadeOut(animationSpec = tween(130, easing = FastOutSlowInEasing)),
    ) {
      Surface(
        shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        tonalElevation = 0.dp,
        shadowElevation = 0.dp,
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        modifier =
          Modifier.fillMaxWidth()
            .widthIn(max = 640.dp)
            .statusBarsPadding()
            .navigationBarsPadding()
            .clickable(
              interactionSource = remember { MutableInteractionSource() },
              indication = null,
              onClick = {},
            ),
      ) {
        Column(modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp)) {
          Box(
            modifier =
              Modifier.align(Alignment.CenterHorizontally)
                .padding(top = 10.dp, bottom = 8.dp)
                .width(36.dp)
                .height(4.dp)
                .clip(RoundedCornerShape(2.dp))
                .background(MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.35f)),
          )
      Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
      ) {
        Column {
          Text(
            text = stringResource(R.string.browser_tabs_title, tabs.size),
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.Bold,
          )
          Text(
            text = stringResource(R.string.browser_swipe_close_hint),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
          )
        }

        FilledTonalButton(
          onClick = {
            onNewTab()
            onDismiss()
          },
          modifier = Modifier.testTag("tab_switcher_new_tab_button"),
        ) {
          Icon(Icons.Filled.Add, contentDescription = null, modifier = Modifier.size(18.dp))
          Spacer(modifier = Modifier.width(4.dp))
          Text(stringResource(R.string.browser_new_tab))
        }
      }

      Spacer(modifier = Modifier.height(10.dp))

      LazyColumn(
        contentPadding = PaddingValues(bottom = 28.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
        modifier = Modifier.fillMaxWidth(),
      ) {
        items(
          items = tabs,
          key = { it.id },
          contentType = { if (it.isHomePage) "home_tab" else "web_tab" },
        ) { tab ->
          val isActive = tab.id == activeTabId
          val dismissState = rememberSwipeToDismissBoxState()

          LaunchedEffect(dismissState.currentValue) {
            if (
              dismissState.currentValue == SwipeToDismissBoxValue.StartToEnd ||
                dismissState.currentValue == SwipeToDismissBoxValue.EndToStart
            ) {
              onCloseTab(tab.id)
            }
          }

          SwipeToDismissBox(
            state = dismissState,
            enableDismissFromStartToEnd = true,
            enableDismissFromEndToStart = true,
            backgroundContent = {
              val align =
                if (dismissState.dismissDirection == SwipeToDismissBoxValue.StartToEnd) {
                  Alignment.CenterStart
                } else {
                  Alignment.CenterEnd
                }
              Box(
                modifier =
                  Modifier.fillMaxSize()
                    .clip(MaterialTheme.shapes.medium)
                    .background(MaterialTheme.colorScheme.errorContainer)
                    .padding(horizontal = 18.dp),
                contentAlignment = align,
              ) {
                Icon(
                  imageVector = Icons.Filled.Delete,
                  contentDescription = stringResource(R.string.action_delete),
                  tint = MaterialTheme.colorScheme.onErrorContainer,
                )
              }
            },
            modifier = Modifier.testTag("tab_swipe_item_${tab.id}"),
          ) {
            Card(
              shape = MaterialTheme.shapes.medium,
              colors =
                CardDefaults.cardColors(
                  containerColor =
                    if (isActive) MaterialTheme.colorScheme.primaryContainer
                    else MaterialTheme.colorScheme.surfaceContainerLow
                ),
              border =
                if (isActive) BorderStroke(1.5.dp, MaterialTheme.colorScheme.primary)
                else null,
              modifier =
                Modifier.fillMaxWidth().clickable {
                  onSelectTab(tab.id)
                  onDismiss()
                },
            ) {
              Row(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
              ) {
                Icon(
                  imageVector = if (tab.isHomePage) Icons.Filled.Home else Icons.Filled.Public,
                  contentDescription = null,
                  tint =
                    if (isActive) MaterialTheme.colorScheme.onPrimaryContainer
                    else MaterialTheme.colorScheme.primary,
                  modifier = Modifier.size(20.dp),
                )
                Spacer(modifier = Modifier.width(10.dp))
                Column(modifier = Modifier.weight(1f)) {
                  Text(
                    text =
                      if (tab.isHomePage) stringResource(R.string.browser_tab_home_title)
                      else tab.title.ifBlank { tab.url },
                    style = MaterialTheme.typography.bodyMedium,
                    fontWeight = if (isActive) FontWeight.SemiBold else FontWeight.Medium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                  )
                  if (!tab.isHomePage && tab.url.isNotBlank()) {
                    Text(
                      text = tab.url,
                      style = MaterialTheme.typography.labelSmall,
                      color = MaterialTheme.colorScheme.onSurfaceVariant,
                      maxLines = 1,
                      overflow = TextOverflow.Ellipsis,
                    )
                  }
                }
                IconButton(
                  onClick = { onCloseTab(tab.id) },
                  modifier = Modifier.testTag("tab_close_button_${tab.id}"),
                ) {
                  Icon(
                    imageVector = Icons.Filled.Close,
                    contentDescription = stringResource(R.string.action_close),
                    modifier = Modifier.size(18.dp),
                  )
                }
              }
            }
          }
        }
      }
      }
    }
  }
}
}
