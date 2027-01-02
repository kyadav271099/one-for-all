package com.oneforall.oneforall.ui.browser

import android.graphics.BitmapFactory
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Shield
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.oneforall.oneforall.AppExecutors
import com.oneforall.oneforall.R
import com.oneforall.oneforall.nativebridge.BrowserFavoriteDto
import com.oneforall.oneforall.ui.theme.LocalOneForAllSpacing
import java.io.File
import kotlinx.coroutines.withContext

/**
 * Customizable Browser Home Screen with favorites grid, "+ Add Shortcut" dialog,
 * long-press Edit/Delete menu, and Rust-cached favicons (`nativeAddFavorite`).
 */
@Composable
fun BrowserHomeScreen(
  favorites: List<BrowserFavoriteDto>,
  orbotEnabled: Boolean,
  adblockEnabled: Boolean,
  adblockRulesCount: Int,
  onOpenUrl: (String) -> Unit,
  onAddFavorite: (title: String, url: String) -> Unit,
  onEditFavorite: (oldUrl: String, newTitle: String, newUrl: String) -> Unit,
  onRemoveFavorite: (url: String) -> Unit,
  modifier: Modifier = Modifier,
) {
  val spacing = LocalOneForAllSpacing.current
  var showAddDialog by remember { mutableStateOf(false) }
  var editingFavorite by remember { mutableStateOf<BrowserFavoriteDto?>(null) }

  Box(modifier = modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
    Column(
      modifier = Modifier.fillMaxSize().widthIn(max = 720.dp).padding(horizontal = spacing.screenHorizontal),
    ) {
      Spacer(modifier = Modifier.height(12.dp))

      // Compact status banner showing Brave AdBlock & Orbot protection
      Card(
        shape = MaterialTheme.shapes.medium,
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
        modifier = Modifier.fillMaxWidth(),
      ) {
        Column(modifier = Modifier.fillMaxWidth().padding(spacing.cardPadding)) {
          Text(
            text = stringResource(R.string.browser_home_title),
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.Bold,
          )
          Text(
            text = stringResource(R.string.browser_home_subtitle),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
          )
          Spacer(modifier = Modifier.height(8.dp))
          Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Surface(
              shape = CircleShape,
              color =
                if (adblockEnabled) MaterialTheme.colorScheme.primaryContainer
                else MaterialTheme.colorScheme.surfaceContainerHigh,
            ) {
              Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Shield,
                  contentDescription = null,
                  tint =
                    if (adblockEnabled) MaterialTheme.colorScheme.onPrimaryContainer
                    else MaterialTheme.colorScheme.onSurfaceVariant,
                  modifier = Modifier.size(14.dp),
                )
                Text(
                  text = if (adblockEnabled) "AdBlock ($adblockRulesCount)" else "AdBlock Off",
                  style = MaterialTheme.typography.labelSmall,
                  color =
                    if (adblockEnabled) MaterialTheme.colorScheme.onPrimaryContainer
                    else MaterialTheme.colorScheme.onSurfaceVariant,
                )
              }
            }

            Surface(
              shape = CircleShape,
              color =
                if (orbotEnabled) MaterialTheme.colorScheme.secondaryContainer
                else MaterialTheme.colorScheme.surfaceContainerHigh,
            ) {
              Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
              ) {
                Icon(
                  imageVector = Icons.Filled.Security,
                  contentDescription = null,
                  tint =
                    if (orbotEnabled) MaterialTheme.colorScheme.onSecondaryContainer
                    else MaterialTheme.colorScheme.onSurfaceVariant,
                  modifier = Modifier.size(14.dp),
                )
                Text(
                  text = if (orbotEnabled) "Orbot Tor ON" else "Direct Connection",
                  style = MaterialTheme.typography.labelSmall,
                  color =
                    if (orbotEnabled) MaterialTheme.colorScheme.onSecondaryContainer
                    else MaterialTheme.colorScheme.onSurfaceVariant,
                )
              }
            }
          }
        }
      }

      Spacer(modifier = Modifier.height(12.dp))

      // Customizable Favorites Grid + "+ Add Shortcut" tile
      LazyVerticalGrid(
        columns = GridCells.Adaptive(minSize = 96.dp),
        contentPadding = PaddingValues(bottom = 96.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
        modifier = Modifier.fillMaxSize().testTag("browser_favorites_grid"),
      ) {
        items(
          items = favorites,
          key = { it.id.ifBlank { it.url } },
          contentType = { "favorite_tile" },
        ) { fav ->
          FavoriteShortcutTile(
            favorite = fav,
            onClick = { onOpenUrl(fav.url) },
            onEdit = { editingFavorite = fav },
            onDelete = { onRemoveFavorite(fav.url) },
          )
        }

        item(key = "__add_shortcut__", contentType = "add_shortcut") {
          Card(
            shape = MaterialTheme.shapes.medium,
            colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerHigh),
            onClick = { showAddDialog = true },
            modifier = Modifier.fillMaxWidth().height(104.dp).testTag("browser_add_shortcut_tile"),
          ) {
            Column(
              modifier = Modifier.fillMaxSize().padding(8.dp),
              horizontalAlignment = Alignment.CenterHorizontally,
              verticalArrangement = Arrangement.Center,
            ) {
              Surface(
                shape = CircleShape,
                color = MaterialTheme.colorScheme.primaryContainer,
                modifier = Modifier.size(40.dp),
              ) {
                Box(contentAlignment = Alignment.Center) {
                  Icon(
                    imageVector = Icons.Filled.Add,
                    contentDescription = stringResource(R.string.browser_add_shortcut),
                    tint = MaterialTheme.colorScheme.onPrimaryContainer,
                  )
                }
              }
              Spacer(modifier = Modifier.height(6.dp))
              Text(
                text = stringResource(R.string.browser_add_shortcut),
                style = MaterialTheme.typography.labelSmall,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
              )
            }
          }
        }
      }
    }
  }

  if (showAddDialog) {
    ShortcutEditorDialog(
      dialogTitle = stringResource(R.string.browser_add_shortcut),
      initialTitle = "",
      initialUrl = "",
      onDismiss = { showAddDialog = false },
      onSave = { title, url ->
        onAddFavorite(title, BrowserTabManager.normalizeUrlOrSearch(url))
        showAddDialog = false
      },
    )
  }

  editingFavorite?.let { target ->
    ShortcutEditorDialog(
      dialogTitle = stringResource(R.string.browser_edit_shortcut),
      initialTitle = target.title,
      initialUrl = target.url,
      onDismiss = { editingFavorite = null },
      onSave = { title, url ->
        onEditFavorite(target.url, title, BrowserTabManager.normalizeUrlOrSearch(url))
        editingFavorite = null
      },
    )
  }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun FavoriteShortcutTile(
  favorite: BrowserFavoriteDto,
  onClick: () -> Unit,
  onEdit: () -> Unit,
  onDelete: () -> Unit,
) {
  var showMenu by remember { mutableStateOf(false) }

  val cachedBitmap by
    produceState<ImageBitmap?>(initialValue = null, key1 = favorite.faviconPath) {
      val path = favorite.faviconPath
      value =
        if (!path.isNullOrBlank()) {
          withContext(AppExecutors.thumbDispatcher) {
            if (File(path).isFile) {
              runCatching { BitmapFactory.decodeFile(path)?.asImageBitmap() }.getOrNull()
            } else {
              null
            }
          }
        } else {
          null
        }
    }

  Box {
    Card(
      shape = MaterialTheme.shapes.medium,
      colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
      modifier =
        Modifier.fillMaxWidth()
          .height(104.dp)
          .testTag("favorite_tile_${favorite.id}")
          .combinedClickable(
            onClick = onClick,
            onLongClick = { showMenu = true },
          ),
    ) {
      Column(
        modifier = Modifier.fillMaxSize().padding(8.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
      ) {
        val bmp = cachedBitmap
        if (bmp != null) {
          Image(
            bitmap = bmp,
            contentDescription = favorite.title,
            contentScale = ContentScale.Crop,
            modifier = Modifier.size(40.dp).clip(CircleShape),
          )
        } else {
          Surface(
            shape = CircleShape,
            color = MaterialTheme.colorScheme.secondaryContainer,
            modifier = Modifier.size(40.dp),
          ) {
            Box(contentAlignment = Alignment.Center) {
              val monogram =
                favorite.title.trim().firstOrNull()?.uppercaseChar()?.toString()
                  ?: BrowserTabManager.extractHostDomain(favorite.url)
                    .firstOrNull()
                    ?.uppercaseChar()
                    ?.toString()
                  ?: "W"
              Text(
                text = monogram,
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.Bold,
                color = MaterialTheme.colorScheme.onSecondaryContainer,
              )
            }
          }
        }
        Spacer(modifier = Modifier.height(6.dp))
        Text(
          text = favorite.title.ifBlank { BrowserTabManager.extractHostDomain(favorite.url) },
          style = MaterialTheme.typography.labelSmall,
          textAlign = TextAlign.Center,
          maxLines = 2,
          overflow = TextOverflow.Ellipsis,
        )
      }
    }

    if (showMenu) {
      DropdownMenu(
        expanded = true,
        onDismissRequest = { showMenu = false },
      ) {
        DropdownMenuItem(
          text = { Text(stringResource(R.string.browser_edit_shortcut)) },
          leadingIcon = { Icon(Icons.Filled.Edit, contentDescription = null) },
          onClick = {
            showMenu = false
            onEdit()
          },
        )
        DropdownMenuItem(
          text = {
            Text(
              text = stringResource(R.string.action_delete),
              color = MaterialTheme.colorScheme.error,
            )
          },
          leadingIcon = {
            Icon(
              imageVector = Icons.Filled.Delete,
              contentDescription = null,
              tint = MaterialTheme.colorScheme.error,
            )
          },
          onClick = {
            showMenu = false
            onDelete()
          },
        )
      }
    }
  }
}

@Composable
private fun ShortcutEditorDialog(
  dialogTitle: String,
  initialTitle: String,
  initialUrl: String,
  onDismiss: () -> Unit,
  onSave: (title: String, url: String) -> Unit,
) {
  var title by remember { mutableStateOf(initialTitle) }
  var url by remember { mutableStateOf(initialUrl) }

  AlertDialog(
    onDismissRequest = onDismiss,
    title = { Text(dialogTitle) },
    text = {
      Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
          value = title,
          onValueChange = { title = it },
          label = { Text(stringResource(R.string.browser_shortcut_title)) },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("shortcut_title_input"),
        )
        OutlinedTextField(
          value = url,
          onValueChange = { url = it },
          label = { Text(stringResource(R.string.browser_shortcut_url)) },
          placeholder = { Text("https://drive.proton.me/u/1") },
          singleLine = true,
          modifier = Modifier.fillMaxWidth().testTag("shortcut_url_input"),
        )
      }
    },
    confirmButton = {
      Button(
        onClick = { onSave(title.trim().ifEmpty { url.trim() }, url.trim()) },
        enabled = url.isNotBlank(),
        modifier = Modifier.testTag("shortcut_save_button"),
      ) {
        Text(stringResource(R.string.action_save))
      }
    },
    dismissButton = {
      TextButton(onClick = onDismiss) {
        Text(stringResource(R.string.action_cancel))
      }
    },
  )
}
