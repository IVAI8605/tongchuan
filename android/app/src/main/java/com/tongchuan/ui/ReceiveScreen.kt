package com.tongchuan.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ListItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.unit.dp
import com.tongchuan.RecentItem
import com.tongchuan.TcController

/**
 * 接收页（v1.5.0）：只保留「最近接收」一张卡。
 * 1.4.6 顶部又放了一张「最近一次接收」摘要，和列表第一条重复；
 * 现在摘要变成列表上方的一行小字，不再占一张卡。
 */
@Composable
fun ReceiveScreen(controller: TcController) {
    val ui = controller.getUi()

    LazyColumn(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (ui.recvReceiving) {
            item {
                SectionCard(title = "正在接收") {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        if (ui.recvProgress > 0) {
                            LinearProgressIndicator(
                                progress = { ui.recvProgress / 100f },
                                modifier = Modifier.fillMaxWidth(),
                            )
                        } else {
                            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                        }
                        if (ui.recvProgressText.isNotEmpty()) {
                            Text(
                                text = ui.recvProgressText,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        if (ui.recvSpeedText.isNotEmpty()) {
                            Text(
                                text = ui.recvSpeedText,
                                style = MaterialTheme.typography.titleSmall,
                                color = MaterialTheme.colorScheme.onSurface,
                            )
                        }
                    }
                }
            }
        }

        item {
            SectionCard(title = "最近接收") {
                if (ui.lastRecvText.isNotEmpty()) {
                    Text(
                        text = ui.lastRecvText,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outline.copy(alpha = 0.12f))
                }

                if (ui.recent.isEmpty()) {
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(
                            text = "还没有收到文件",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        Text(
                            text = "保持常驻接收，同一 Wi-Fi 下的电脑或手机会自动发现本机。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                } else {
                    Column {
                        ui.recent.forEach { recent ->
                            RecentRow(recent) { controller.openReceived(recent.file) }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun RecentRow(item: RecentItem, onClick: () -> Unit) {
    // 用户把文件从落点文件夹里删掉后，记录不消失：灰显 + 删除线，点一下提示文件已不在。
    val gone = !item.exists
    val fg = if (gone) MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f) else Color.Unspecified
    ListItem(
        headlineContent = {
            Text(
                item.name,
                style = MaterialTheme.typography.bodyMedium,
                color = fg,
                textDecoration = if (gone) TextDecoration.LineThrough else null,
                maxLines = 1,
                overflow = androidx.compose.ui.text.style.TextOverflow.Ellipsis,
            )
        },
        supportingContent = {
            Text(
                if (gone) "文件已不存在 · ${item.sizeText} · ${item.timeText}"
                else "${item.sizeText}  ·  ${item.timeText}",
                style = MaterialTheme.typography.bodySmall,
                color = fg,
            )
        },
        modifier = Modifier.fillMaxWidth().clickable { onClick() },
    )
}
