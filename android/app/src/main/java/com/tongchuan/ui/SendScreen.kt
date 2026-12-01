package com.tongchuan.ui

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.tongchuan.DestOption
import com.tongchuan.HistoryItem
import com.tongchuan.PeerEntry
import com.tongchuan.TcController

/**
 * 发送页（v1.5.0）：三块，顺序固定为
 * 发送到（含附近设备） → 发送内容（含开始发送/进度） → 接收与记录。
 * 相比 1.4.6，去掉了独立的「开始发送」和「附近设备」两张卡，目标与设备放在一起，
 * 避免用户在上方选一次目标、下方又看一遍设备表。
 */
@Composable
fun SendScreen(controller: TcController) {
    val ui = controller.getUi()

    LazyColumn(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            SectionCard(title = "发送到") {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable { controller.discoverPeersAsync() },
                    shape = MaterialTheme.shapes.medium,
                    color = MaterialTheme.colorScheme.surfaceContainerLow,
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "当前目标",
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                            Text(
                                text = ui.sendTargetText,
                                style = MaterialTheme.typography.titleSmall,
                                color = MaterialTheme.colorScheme.onSurface,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Text(
                            text = "发现",
                            style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.primary,
                        )
                    }
                }

                if (ui.peers.isEmpty()) {
                    Text(
                        text = "点上面一行开始发现附近设备",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        ui.peers.forEach { peer ->
                            PeerRow(peer) { controller.togglePeer(peer.addr, peer.fp, peer.name) }
                        }
                    }
                }
            }
        }

        item {
            SectionCard(title = "发送内容") {
                if (ui.pickedItems.isEmpty()) {
                    Text(
                        text = "还没有选择文件或文件夹",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        // v1.8.0：已选项支持长按菜单（删除此项 / 清空已选）。
                        // 控制器最多给 8 条名字 + 一条「…共 N 项」摘要，摘要行不参与长按。
                        ui.pickedItems.forEachIndexed { index, name ->
                            if (name.startsWith("…共 ")) {
                                Text(
                                    text = name,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            } else {
                                PickedRow(
                                    name = name,
                                    onRemove = { controller.removePickedAt(index) },
                                    onClear = { controller.clearPickedItems() },
                                )
                            }
                        }
                    }
                }

                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(
                        onClick = { controller.pickSendFiles() },
                        modifier = Modifier.weight(1f),
                    ) { Text("选文件") }
                    OutlinedButton(
                        onClick = { controller.pickSendFolder() },
                        modifier = Modifier.weight(1f),
                    ) { Text("选文件夹") }
                }
                if (ui.pickedText.isNotEmpty()) {
                    Text(
                        text = ui.pickedText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Checkbox(
                        checked = ui.force,
                        onCheckedChange = { controller.setForce(it) },
                    )
                    Column {
                        Text("强制重传", style = MaterialTheme.typography.bodySmall)
                        Text(
                            "同名文件不跳过",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }

                HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))

                Button(
                    onClick = { controller.startSend() },
                    enabled = !ui.sendRunning,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(if (ui.sendRunning) "正在发送…" else "开始发送")
                }

                if (ui.sendRunning) {
                    if (ui.sendIndeterminate) {
                        LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                    } else {
                        LinearProgressIndicator(
                            progress = { ui.sendProgress / 100f },
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                    Text(
                        text = ui.sendProgressText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (!ui.sendCancelling) {
                            OutlinedButton(
                                onClick = { controller.togglePauseSend() },
                                modifier = Modifier.weight(1f),
                            ) {
                                Text(if (ui.sendPaused) "继续" else "暂停")
                            }
                        }
                        OutlinedButton(
                            onClick = { controller.cancelSend() },
                            modifier = Modifier.weight(1f),
                        ) { Text("取消") }
                    }
                } else if (ui.sendProgressText.isNotEmpty()) {
                    Text(
                        text = ui.sendProgressText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }

        item {
            SectionCard(title = "接收与记录") {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = "接收位置",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Text(
                            text = ui.destText,
                            style = MaterialTheme.typography.bodyMedium,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    TextButton(onClick = { controller.chooseDestination() }) { Text("更换") }
                }

                HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))

                Text("最近发送", style = MaterialTheme.typography.titleSmall)
                if (ui.history.isEmpty()) {
                    Text(
                        text = "还没有发送记录",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        ui.history.forEach { HistoryRow(it) }
                    }
                }
            }
        }
    }

    if (ui.destDialogVisible) {
        DestinationDialog(
            options = ui.destOptions,
            currentId = ui.destId,
            onPick = { controller.applyDestination(it) },
            onDismiss = { controller.dismissDestDialog() },
        )
    }

    if (ui.cancelConfirmVisible) {
        AlertDialog(
            onDismissRequest = { controller.dismissCancelDialog() },
            title = { Text("取消发送？") },
            text = { Text("已传的部分会留在对方那边（下次同名发送可续传），未传的不会再发。") },
            confirmButton = {
                TextButton(onClick = { controller.confirmCancelSend() }) { Text("取消发送") }
            },
            dismissButton = {
                TextButton(onClick = { controller.dismissCancelDialog() }) { Text("继续发送") }
            },
        )
    }
}

/**
 * 已选项行（v1.8.0）：长按弹出「删除此项 / 清空已选」。
 * 单击不做动作，避免误触；菜单锚在行上，与网页端右键/长按菜单行为一致。
 */
@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun PickedRow(name: String, onRemove: () -> Unit, onClear: () -> Unit) {
    var expanded by remember { mutableStateOf(false) }
    Box {
        Text(
            text = name,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurface,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier
                .fillMaxWidth()
                .combinedClickable(onClick = {}, onLongClick = { expanded = true })
                .padding(vertical = 2.dp),
        )
        DropdownMenu(expanded = expanded, onDismissRequest = { expanded = false }) {
            DropdownMenuItem(
                text = { Text("删除此项") },
                onClick = {
                    expanded = false
                    onRemove()
                },
            )
            DropdownMenuItem(
                text = { Text("清空已选") },
                onClick = {
                    expanded = false
                    onClear()
                },
            )
        }
    }
}

@Composable
private fun PeerRow(peer: PeerEntry, onToggle: () -> Unit) {
    if (peer.addr.isEmpty()) {
        Text(
            text = peer.name,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(vertical = 6.dp),
        )
        return
    }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { onToggle() }
            .padding(vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = peer.selected, onCheckedChange = { onToggle() })
        Column(modifier = Modifier.weight(1f)) {
            Text(peer.name, style = MaterialTheme.typography.bodyMedium)
            Text(
                text = peer.addr,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun HistoryRow(item: HistoryItem) {
    Text(
        text = item.text,
        style = MaterialTheme.typography.bodySmall,
        color = if (item.ok) MaterialTheme.colorScheme.onSurfaceVariant
        else MaterialTheme.colorScheme.error,
    )
}

@Composable
private fun DestinationDialog(
    options: List<DestOption>,
    currentId: String,
    onPick: (Int) -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("接收位置") },
        text = {
            Column {
                TextButton(onClick = { onPick(0) }, modifier = Modifier.fillMaxWidth()) {
                    val dn = options.firstOrNull { it.isDefault }?.name
                    val label = if (dn != null) "$dn（默认文件夹）" else "默认位置"
                    Text(if (currentId.isEmpty()) "● $label" else label)
                }
                options.forEachIndexed { index, opt ->
                    TextButton(
                        onClick = { onPick(index + 1) },
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        val label = if (opt.isDefault) "${opt.name}（默认文件夹）" else opt.name
                        Text(if (opt.id == currentId) "● $label" else label)
                    }
                }
            }
        },
        confirmButton = {
            TextButton(onClick = onDismiss) { Text("取消") }
        },
    )
}
