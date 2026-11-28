package com.tongchuan.ui.theme

import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Shapes

/**
 * 圆角只保留三档：控件 8、卡片 16、对话框 20。
 * 原来的 4/8/12/16/28 五档在界面上其实分不出来，只是让卡片看起来更「圆润」。
 */
val TongchuanShapes = Shapes(
    extraSmall = RoundedCornerShape(6),
    small = RoundedCornerShape(8),
    medium = RoundedCornerShape(12),
    large = RoundedCornerShape(16),
    extraLarge = RoundedCornerShape(20),
)
