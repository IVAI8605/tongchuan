package com.tongchuan.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.tongchuan.TcController
import com.tongchuan.TrustItem

/**
 * 设置页（v1.5.0）：接收目录 → 常驻接收 → 安全 → 高级设置（默认收起） → 关于与引导。
 * 相比 1.4.6：目录说明只留当前落点和必要警告；敏感权限不再放在正文显眼位置，
 * 收进「高级设置」，每题先弹用途/边界/可拒绝说明，确认后才跳系统页；
 * 底部新增「再看一次使用引导」，首次引导本身在 MainScreen 里统一弹。
 */
@Composable
fun SettingsScreen(controller: TcController, onShowGuide: () -> Unit) {
    val ui = controller.getUi()
    var advancedOpen by rememberSaveable { mutableStateOf(false) }
    // 空串=不弹；files/a11y/battery 对应三项敏感权限的用途声明
    var notice by remember { mutableStateOf("") }

    LazyColumn(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            SectionCard(title = "接收目录") {
                Text(
                    text = ui.receiveDirText,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 4,
                    overflow = TextOverflow.Ellipsis,
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedButton(
                        onClick = { controller.openReceiveDirPicker() },
                        modifier = Modifier.weight(1f),
                    ) { Text("更换目录") }
                    TextButton(onClick = { controller.restoreDefaultRecvDir() }) {
                        Text("恢复默认")
                    }
                }
            }
        }

        item {
            SectionCard(title = "常驻接收") {
                StatusCard(text = ui.statusText, ok = ui.statusOk)
                Button(
                    onClick = {
                        if (ui.recvRunning) controller.stopRecv() else controller.startRecv()
                    },
                    enabled = !ui.recvPending,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        when {
                            ui.recvPending -> "正在切换…"
                            ui.recvRunning -> "停止常驻接收"
                            else -> "启动常驻接收"
                        }
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.End,
                ) {
                    TextButton(onClick = { controller.refreshAll() }) { Text("刷新状态") }
                }
            }
        }

        item {
            SectionCard(title = "安全") {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("启用安全功能", style = MaterialTheme.typography.bodyMedium)
                    }
                    Switch(
                        checked = ui.securityEnabled,
                        onCheckedChange = { controller.setSecurityEnabled(it) },
                    )
                }
                if (!ui.securityEnabled) {
                    Text(
                        text = "开启后可管理信任设备与配对；关闭只是收起入口，不影响已建立连接的接收。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))

                    Text("发现与信任", style = MaterialTheme.typography.titleSmall)
                    OutlinedButton(
                        onClick = { controller.discoverPeersAsync() },
                        modifier = Modifier.fillMaxWidth(),
                    ) { Text("发现附近的设备") }
                    Text(
                        text = "未批准的电脑一律拒绝，批准后可正常接收。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    ui.trust.forEach { TrustRow(it, controller) }

                    HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))

                    Text("配对", style = MaterialTheme.typography.titleSmall)
                    OutlinedTextField(
                        value = ui.pairCode,
                        onValueChange = { controller.setPairCode(it) },
                        label = { Text("配对码 / 一次性令牌") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Text(
                        text = ui.selfFpText,
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }

        item {
            SectionCard(title = "高级设置") {
                // v1.6.3：截图自动发送改成用户显式开关（默认关）。
                // 以前 ReceiverService.onCreate 无条件启动监听，用户既关不掉也不知道它存在；
                // 而目标地址是「最后一次发送过的设备」，等于截图会静默发给某个具体的人。
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("截图自动发送", style = MaterialTheme.typography.bodyMedium)
                        Text(
                            text = if (ui.screenshotAutoSend) {
                                "开：新截图会自动发给当前选中的设备"
                            } else {
                                "关：截图不会被自动发送"
                            },
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Switch(
                        checked = ui.screenshotAutoSend,
                        onCheckedChange = { controller.setScreenshotAutoSend(it) },
                    )
                }
                Text(
                    text = "截图常含聊天记录、验证码、证件信息。开启后每张新截图都会自动发给" +
                        "「当前选中的设备」，不再询问。不确定就先别开。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))

                Text(
                    text = "权限只在特定场景使用，不开也能正常收发。点开先看用途，再决定是否去系统设置。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                TextButton(
                    onClick = { advancedOpen = !advancedOpen },
                    modifier = Modifier.fillMaxWidth(),
                ) { Text(if (advancedOpen) "收起权限说明" else "展开权限说明与入口") }

                if (advancedOpen) {
                    HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))

                    PermissionRow(
                        label = "所有文件访问",
                        state = if (ui.hasAllFilesAccess) "已授权" else "未授权",
                        action = "查看说明",
                        onClick = { notice = "files" },
                    )
                    Text(
                        text = "只用于把你选定的文件夹作为接收目录写入；不扫描、不读取、不上传其他文件。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )

                    PermissionRow(
                        label = "无障碍增强",
                        state = if (ui.keepAliveEnabled) "已开启" else "未开启",
                        action = "查看说明",
                        onClick = { notice = "a11y" },
                    )
                    Text(
                        text = "只用于系统清理后台时保持接收；不读取屏幕内容、不模拟点击、不收集输入。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )

                    PermissionRow(
                        label = "电池白名单",
                        state = "",
                        action = "查看说明",
                        onClick = { notice = "battery" },
                    )
                    Text(
                        text = "只减少系统休眠对接收的影响；不改变其他应用，也不常驻唤醒。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }

        item {
            SectionCard(title = "软件更新") {
                Text(
                    text = ui.updateStatusText.ifEmpty { "当前版本 v${ui.versionName}" },
                    style = MaterialTheme.typography.bodyMedium,
                )
                if (ui.updateAvailable && ui.updateSizeText.isNotEmpty()) {
                    Text(
                        text = "安装包约 ${ui.updateSizeText}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                if (ui.updateDownloading) {
                    LinearProgressIndicator(
                        progress = { ui.updateProgress / 100f },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Text(
                        text = ui.updateProgressText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                if (ui.updateError.isNotEmpty()) {
                    Text(
                        text = ui.updateError,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedButton(
                        onClick = { controller.checkUpdate(true) },
                        enabled = !ui.updateChecking && !ui.updateDownloading,
                        modifier = Modifier.weight(1f),
                    ) { Text(if (ui.updateChecking) "检查中…" else "检查更新") }
                    when {
                        ui.updateDownloading -> OutlinedButton(
                            onClick = { controller.cancelUpdateDownload() },
                            modifier = Modifier.weight(1f),
                        ) { Text("取消下载") }
                        ui.updateReady -> Button(
                            onClick = { controller.installDownloadedUpdate() },
                            modifier = Modifier.weight(1f),
                        ) { Text("安装") }
                        ui.updateAvailable -> Button(
                            onClick = { controller.startUpdateDownload() },
                            modifier = Modifier.weight(1f),
                        ) { Text("下载更新") }
                    }
                }
                if (ui.updateAvailable || ui.updateError.isNotEmpty()) {
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (ui.updateAvailable) {
                            TextButton(onClick = { controller.openUpdateDialog() }) { Text("更新说明") }
                        }
                        if (ui.updateMirror.isNotEmpty()) {
                            TextButton(onClick = { controller.openUpdateMirror() }) { Text("123 网盘下载") }
                        }
                        if (ui.updatePage.isNotEmpty()) {
                            TextButton(onClick = { controller.openUpdatePage() }) { Text("发布页") }
                        }
                    }
                }
            }
        }

        item {
            SectionCard(title = "关于与引导") {
                Text(
                    text = if (ui.versionName.isEmpty()) "局域网通传"
                    else "局域网通传 v${ui.versionName}",
                    style = MaterialTheme.typography.bodyMedium,
                )
                Text(
                    text = "同一 Wi-Fi 下点对点传输，不经过公网。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                OutlinedButton(
                    onClick = onShowGuide,
                    modifier = Modifier.fillMaxWidth(),
                ) { Text("再看一次使用引导") }
            }
        }
    }

    if (notice.isNotEmpty()) {
        val title = when (notice) {
            "files" -> "关于「所有文件访问」"
            "a11y" -> "关于「无障碍增强」"
            else -> "关于「电池白名单」"
        }
        val lines = when (notice) {
            "files" -> listOf(
                "用途：把接收到的文件写进你选择的文件夹（例如 Download/局域网通传）。",
                "边界：不扫描其他目录、不读取文件内容、不上传任何文件。",
                "可拒绝：不授权时仍可用默认目录接收；授权后可随时在系统设置撤销。",
            )
            "a11y" -> listOf(
                "用途：系统清理后台时，帮助接收服务保持存活并自动恢复。",
                "边界：不读取屏幕内容、不模拟点击、不获取输入内容，也不控制其他应用。",
                "可拒绝：不开启也能正常收发，只是后台存活时间可能变短；可随时撤销。",
            )
            else -> listOf(
                "用途：减少系统休眠时对接收服务的限制。",
                "边界：不改变其他应用，也不持续唤醒设备。",
                "可拒绝：不设置也能用，只是长时间后台接收可能被系统暂停。",
            )
        }
        AlertDialog(
            onDismissRequest = { notice = "" },
            title = { Text(title) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    lines.forEach { line ->
                        Text(
                            text = line,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))
                    Text(
                        text = "通传的文件只在你和对方设备之间传输，不经过云端。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        val which = notice
                        notice = ""
                        when (which) {
                            "files" -> controller.requestAllFiles()
                            "a11y" -> controller.openAccessibility()
                            else -> controller.openBatteryWhiteList()
                        }
                    },
                ) { Text("去系统设置") }
            },
            dismissButton = {
                TextButton(onClick = { notice = "" }) { Text("暂不") }
            },
        )
    }
}

@Composable
private fun PermissionRow(label: String, state: String, action: String, onClick: () -> Unit) {
    Row(
        modifier = Modifier.fillMaxWidth().padding(vertical = 3.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(label, style = MaterialTheme.typography.bodyMedium)
            if (state.isNotEmpty()) {
                Text(
                    state,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        TextButton(onClick = onClick) { Text(action) }
    }
}

@Composable
private fun TrustRow(item: TrustItem, controller: TcController) {
    Row(
        modifier = Modifier.fillMaxWidth().padding(vertical = 3.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = item.label,
            style = MaterialTheme.typography.bodySmall,
            modifier = Modifier.weight(1f),
        )
        if (item.fp.isNotEmpty()) {
            TextButton(onClick = {
                if (item.pending) controller.approve(item.fp) else controller.revoke(item.fp)
            }) {
                Text(if (item.pending) "批准" else "撤销")
            }
        }
    }
}
