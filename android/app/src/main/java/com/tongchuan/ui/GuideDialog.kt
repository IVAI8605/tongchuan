package com.tongchuan.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp

/**
 * v1.5.0 首次使用引导：三步，只讲「先做什么、再做什么」。
 * 首次启动自动弹出；设置页「再看一次使用引导」可重复打开。
 *
 * 用应用内覆盖层而不是 Dialog：应用刚装好首次启动时窗口会重建，
 * Dialog 可能被系统提前 dismiss，从而误把「已看过」写进本地标记。
 */
private data class GuideStep(
    val title: String,
    val body: String,
    val points: List<String>,
)

private val AndroidGuideSteps = listOf(
    GuideStep(
        title = "发文件，两步就够",
        body = "先选目标，再选内容，最后点发送。",
        points = listOf(
            "点「发送到」选电脑或手机，同一 Wi-Fi 下会自动发现设备",
            "选文件或文件夹，可以多选",
            "点「开始发送」，进度就在同一张卡片里",
        ),
    ),
    GuideStep(
        title = "收文件，保持常驻",
        body = "常驻接收开着，别人随时能把文件发到这台手机。",
        points = listOf(
            "文件落在「接收」页，点一下即可用默认应用打开",
            "在系统里删掉文件后，记录会灰显，不会凭空消失",
            "接收目录可以改到 Download 或其他文件夹",
        ),
    ),
    GuideStep(
        title = "第一次连接，先配对",
        body = "陌生设备第一次发文件时，配对一次，之后直接发。",
        points = listOf(
            "点右上角扫码图标，扫对方的码或展示自己的码",
            "也可以在设置里输入一次性配对码",
            "开启安全功能后，可在设置里批准或撤销信任设备",
        ),
    ),
)

@Composable
fun GuideOverlay(
    stepIndex: Int,
    onStepChange: (Int) -> Unit,
    onFinish: () -> Unit,
) {
    val step = AndroidGuideSteps[stepIndex.coerceIn(0, AndroidGuideSteps.lastIndex)]
    val interaction = remember { MutableInteractionSource() }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black.copy(alpha = 0.34f))
            // 吞掉遮罩上的点击，避免点穿到下面的发送页；点遮罩不关闭引导
            .clickable(
                interactionSource = interaction,
                indication = null,
                onClick = {},
            ),
        contentAlignment = Alignment.Center,
    ) {
        Surface(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 24.dp, vertical = 32.dp),
            shape = MaterialTheme.shapes.extraLarge,
            color = MaterialTheme.colorScheme.surface,
            tonalElevation = 0.dp,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                Text(
                    text = "使用引导  ${stepIndex + 1} / ${AndroidGuideSteps.size}",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.primary,
                )
                Text(
                    text = step.title,
                    style = MaterialTheme.typography.titleLarge,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = step.body,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Surface(
                    modifier = Modifier.fillMaxWidth(),
                    shape = MaterialTheme.shapes.large,
                    color = MaterialTheme.colorScheme.surfaceContainerLow,
                    border = BorderStroke(
                        1.dp,
                        MaterialTheme.colorScheme.outline.copy(alpha = 0.14f),
                    ),
                ) {
                    Column(
                        modifier = Modifier.padding(14.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        step.points.forEach { line ->
                            Row(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalAlignment = Alignment.Top,
                            ) {
                                Box(
                                    modifier = Modifier
                                        .padding(top = 7.dp)
                                        .size(5.dp)
                                        .background(MaterialTheme.colorScheme.primary, CircleShape),
                                )
                                Text(
                                    text = line,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                    }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    AndroidGuideSteps.indices.forEach { index ->
                        Box(
                            modifier = Modifier
                                .size(7.dp)
                                .background(
                                    if (index == stepIndex) MaterialTheme.colorScheme.primary
                                    else MaterialTheme.colorScheme.outline.copy(alpha = 0.35f),
                                    CircleShape,
                                ),
                        )
                    }
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Spacer(modifier = Modifier.weight(1f))
                    if (stepIndex > 0) {
                        TextButton(onClick = { onStepChange(stepIndex - 1) }) { Text("上一步") }
                    }
                    Button(
                        onClick = {
                            if (stepIndex >= AndroidGuideSteps.lastIndex) onFinish()
                            else onStepChange(stepIndex + 1)
                        },
                    ) {
                        Text(if (stepIndex >= AndroidGuideSteps.lastIndex) "开始使用" else "下一步")
                    }
                }
            }
        }
    }
}
