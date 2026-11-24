package com.smallthingz.centeral

import androidx.annotation.DrawableRes
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarDefaults
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailDefaults
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp

internal enum class MobileTab(
    val label: String,
    @param:DrawableRes val icon: Int,
    val primary: Boolean = true,
    val available: Boolean = true,
) {
    Overview("Devices", R.drawable.ic_nav_overview),
    Files("Files", R.drawable.ic_nav_files),
    Tunnels("Network", R.drawable.ic_nav_tunnels),
    People("People", R.drawable.ic_nav_people),
    Apps("Apps", R.drawable.ic_nav_apps),
    Account("Settings", R.drawable.ic_nav_account, false),
    // Retain serialized names so an Activity saved by an older version can restore safely.
    Ssh("SSH", R.drawable.ic_nav_ssh, false, false),
    Desktops("Desktops", R.drawable.ic_nav_desktops, false, false),
}

internal val mobileDestinations: List<MobileTab> = MobileTab.entries.filter { it.available }

internal fun MobileTab.visibleDestination(): MobileTab = takeIf { available } ?: MobileTab.Overview

internal fun mobileDestination(value: String?): MobileTab =
    if (value.equals("Home", ignoreCase = true)) MobileTab.Overview
    else if (value.equals("Integrations", ignoreCase = true)) MobileTab.Apps
    else mobileDestinations.firstOrNull {
        it.name.equals(value, ignoreCase = true) || it.label.equals(value, ignoreCase = true)
    } ?: MobileTab.Overview

/** The same destinations use a bar, full-label chooser or rail without changing screen ownership. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun WorkspaceChrome(
    destination: MobileTab,
    onSelect: (MobileTab) -> Unit,
    progress: String?,
    accountId: String = "",
    content: @Composable (PaddingValues) -> Unit,
) {
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val expanded = maxWidth >= 600.dp
        val primaryDestinations = mobileDestinations.filter { it.primary }
        val density = LocalDensity.current
        val direction = LocalLayoutDirection.current
        val textMeasurer = rememberTextMeasurer()
        val labelStyle = MaterialTheme.typography.labelMedium
        val longestLabelPixels = primaryDestinations.maxOf { item ->
            listOf(labelStyle, labelStyle.copy(fontWeight = FontWeight.Bold)).maxOf { style ->
                textMeasurer.measure(AnnotatedString(item.label), style = style,
                    softWrap = false, maxLines = 1).size.width
            }
        }
        val barInsets = NavigationBarDefaults.windowInsets
        val usableBarWidth = with(density) {
            maxWidth - barInsets.getLeft(this, direction).toDp() - barInsets.getRight(this, direction).toDp()
        }
        // Conservative breathing room around measured text, not Material's exact internal padding.
        val labelsFitBar = with(density) { longestLabelPixels.toDp() + 24.dp } <=
            usableBarWidth / primaryDestinations.size
        Row(Modifier.fillMaxSize()) {
            if (expanded) {
                val railInsets = NavigationRailDefaults.windowInsets
                val railViewportHeight = with(density) {
                    this@BoxWithConstraints.maxHeight - (railInsets.getTop(this) + railInsets.getBottom(this)).toDp()
                }
                NavigationRail(
                    modifier = Modifier.fillMaxHeight()
                        .background(MaterialTheme.colorScheme.surfaceContainerLow)
                        .windowInsetsPadding(railInsets)
                        .width(104.dp)
                        .verticalScroll(rememberScrollState()),
                    containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
                    windowInsets = WindowInsets(0, 0, 0, 0),
                    header = {
                        CenteralMark(
                            lineHeight = MaterialTheme.typography.headlineMedium.lineHeight,
                            modifier = Modifier.padding(vertical = 12.dp),
                        )
                    },
                ) {
                    mobileDestinations.forEach { item ->
                        val reveal = remember(item) { BringIntoViewRequester() }
                        LaunchedEffect(destination, railViewportHeight, density.fontScale, density.density) {
                            if (destination == item) {
                                // Let the selected label and updated safe viewport finish layout.
                                // Scroll position is deliberately not a key: manual browsing stays put.
                                withFrameNanos { }
                                withFrameNanos { }
                                reveal.bringIntoView()
                            }
                        }
                        if (item == MobileTab.Account) {
                            HorizontalDivider(Modifier.padding(horizontal = 16.dp, vertical = 8.dp))
                        }
                        NavigationRailItem(
                            modifier = Modifier.bringIntoViewRequester(reveal),
                            selected = destination == item,
                            onClick = { onSelect(item) },
                            icon = { DestinationIcon(item) },
                            label = {
                                Text(
                                    item.label,
                                    modifier = Modifier.fillMaxWidth(),
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                    textAlign = TextAlign.Center,
                                )
                            },
                        )
                    }
                }
            }
            BoxWithConstraints(Modifier.weight(1f)) {
                val accountCaption = if (accountId.isBlank()) null else {
                    val shortId = if (accountId.length > 12)
                        accountId.take(6) + "…" + accountId.takeLast(4) else accountId
                    "Account · $shortId"
                }
                val inlineFilesAccount = if (expanded && destination == MobileTab.Files &&
                    maxHeight < 480.dp && density.fontScale <= 1f && accountCaption != null) {
                    val title = textMeasurer.measure(AnnotatedString(destination.label),
                        style = MaterialTheme.typography.titleLarge, softWrap = false, maxLines = 1)
                    val caption = textMeasurer.measure(AnnotatedString(accountCaption),
                        style = labelStyle, softWrap = false, maxLines = 1)
                    val appBarInsets = TopAppBarDefaults.windowInsets
                    with(density) {
                        // The remaining pane width already excludes the rail and its safe inset.
                        // Reserve conservative edge and inter-text space within the app-bar title slot.
                        val usableWidth = maxWidth - appBarInsets.getLeft(this, direction).toDp() -
                            appBarInsets.getRight(this, direction).toDp() - 48.dp
                        (title.size.width + caption.size.width).toDp() + 16.dp <= usableWidth &&
                            maxOf(title.size.height, caption.size.height).toDp() <= 48.dp
                    }
                } else false
                Scaffold(
                    topBar = {
                        Column {
                            TopAppBar(
                                title = {
                                    if (inlineFilesAccount) {
                                        Row(Modifier.fillMaxWidth().padding(end = 16.dp), horizontalArrangement = Arrangement.SpaceBetween,
                                            verticalAlignment = Alignment.CenterVertically) {
                                            Text(destination.label, style = MaterialTheme.typography.titleLarge,
                                                maxLines = 1, softWrap = false)
                                            Text(requireNotNull(accountCaption), style = labelStyle,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                                maxLines = 1, softWrap = false)
                                        }
                                    } else {
                                        Text(
                                            if (destination == MobileTab.Overview) stringResource(R.string.app_name)
                                            else if (destination == MobileTab.Apps) "App integrations"
                                            else destination.label,
                                        )
                                    }
                                },
                                actions = {
                                    if (!expanded) {
                                        IconButton(
                                            onClick = { onSelect(MobileTab.Account) },
                                            modifier = Modifier.size(48.dp).semantics {
                                                contentDescription = MobileTab.Account.label
                                            },
                                        ) { DestinationIcon(MobileTab.Account) }
                                    }
                                },
                            )
                            // Current account context, not connectivity or provider health.
                            Box(Modifier.fillMaxWidth().windowInsetsPadding(
                                TopAppBarDefaults.windowInsets.only(WindowInsetsSides.Horizontal),
                            )) {
                                if (!inlineFilesAccount && accountCaption != null) {
                                    Text(
                                        accountCaption,
                                        modifier = Modifier.padding(horizontal = 16.dp).padding(bottom = 8.dp),
                                        style = MaterialTheme.typography.labelMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }
                            if (progress != null) {
                                Row(
                                    Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)
                                        .semantics { liveRegion = LiveRegionMode.Polite },
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                                    Spacer(Modifier.width(10.dp))
                                    Text(progress)
                                }
                            }
                        }
                    },
                    bottomBar = {
                        if (!expanded) {
                            if (!labelsFitBar) {
                                WorkspaceNavigationChooser(destination, primaryDestinations, onSelect)
                            } else NavigationBar {
                                primaryDestinations.forEach { item ->
                                    NavigationBarItem(
                                        modifier = Modifier.semantics { contentDescription = item.label },
                                        selected = destination == item,
                                        colors = NavigationBarItemDefaults.colors(selectedTextColor = MaterialTheme.colorScheme.primary),
                                        onClick = { onSelect(item) },
                                        icon = { DestinationIcon(item) },
                                        label = {
                                            Text(item.label, style = labelStyle,
                                                fontWeight = if (destination == item) FontWeight.Bold else labelStyle.fontWeight,
                                                maxLines = 1, overflow = TextOverflow.Ellipsis)
                                        },
                                    )
                                }
                            }
                        }
                    },
                    content = content,
                )
            }
        }
    }
}

@Composable
private fun WorkspaceNavigationChooser(
    destination: MobileTab,
    choices: List<MobileTab>,
    onSelect: (MobileTab) -> Unit,
) {
    var open by remember { mutableStateOf(false) }
    var restoreFocus by remember { mutableStateOf(false) }
    val opener = remember { FocusRequester() }
    fun dismiss() { open = false; restoreFocus = true }
    LaunchedEffect(open, restoreFocus) {
        if (!open && restoreFocus) {
            withFrameNanos { }
            opener.requestFocus()
            restoreFocus = false
        }
    }
    NavigationBar {
        TextButton(
            onClick = { open = true },
            modifier = Modifier.weight(1f).padding(horizontal = 12.dp).heightIn(min = 64.dp)
                .focusRequester(opener).semantics { stateDescription = "Current section: ${destination.label}" },
            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
        ) {
            DestinationIcon(destination)
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(destination.label, style = MaterialTheme.typography.titleMedium)
                Text("Choose section", style = MaterialTheme.typography.labelLarge)
            }
        }
    }
    if (open) {
        AlertDialog(
            onDismissRequest = ::dismiss,
            modifier = Modifier.onPreviewKeyEvent {
                if (it.type == KeyEventType.KeyDown && it.key == Key.Escape) { dismiss(); true } else false
            },
            title = { Text("Choose section") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    choices.forEach { item ->
                        Row(
                            modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)
                                .selectable(selected = destination == item, role = Role.Tab, onClick = {
                                    dismiss()
                                    onSelect(item)
                                }).padding(horizontal = 4.dp, vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            RadioButton(selected = destination == item, onClick = null)
                            Text(item.label, modifier = Modifier.weight(1f),
                                style = MaterialTheme.typography.titleMedium,
                                color = if (destination == item) MaterialTheme.colorScheme.primary
                                    else MaterialTheme.colorScheme.onSurface)
                        }
                    }
                }
            },
            confirmButton = { TextButton(onClick = ::dismiss) { Text("Cancel") } },
        )
    }
}

@Composable
private fun DestinationIcon(destination: MobileTab) {
    Icon(
        painter = painterResource(destination.icon),
        contentDescription = null,
        modifier = Modifier.size(24.dp),
    )
}

@Composable
internal fun WorkspaceAction(
    destination: MobileTab,
    description: String,
    onNavigate: (MobileTab) -> Unit,
) {
    OutlinedButton(
        onClick = { onNavigate(destination) },
        modifier = Modifier.fillMaxWidth().heightIn(min = 72.dp),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
        shape = MaterialTheme.shapes.medium,
    ) {
        Row(
            Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(16.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            DestinationIcon(destination)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(destination.label, style = MaterialTheme.typography.titleMedium)
                Text(
                    description,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

