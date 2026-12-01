package com.tongchuan

import android.content.Context
import android.os.Build
import android.provider.Settings

/**
 * 设备显示名（v1.8.0）。
 *
 * 以前四处都直接用 `Build.MODEL`，华为手机上会显示成 `DUB-AL00` 这类代号，对用户没有意义。
 * 取值顺序固定为：
 *   1. 系统里用户可读的设备名（蓝牙名，Settings.Global.DEVICE_NAME）；
 *   2. 厂商系统属性里的商品名（ro.product.marketname 等，不同 ROM 位置不同）；
 *   3. 内置「代号 → 商品名」映射表（新增机型只加一行）；
 *   4. 实在取不到才退回 `Build.MODEL` 代号。
 */
object DeviceName {
    /**
     * 机型代号 → 商品名。键统一大写，会依次用 MODEL / DEVICE / PRODUCT 去查。
     * 表是唯一需要维护的地方：新增机型加一行即可，不要在别处写机型分支。
     */
    private val MARKET_NAMES = mapOf(
        "DUB-AL00" to "华为畅享 9",
        "DUB-AL10" to "华为畅享 9",
        "DUB-TL00" to "华为畅享 9",
        "DUB-LX1" to "华为畅享 9",
        "DUB-LX2" to "华为畅享 9",
        "DUB-LX3" to "华为畅享 9",
    )

    /** 商品名可能放的位置，按优先级排列。 */
    private val MARKET_PROPS = listOf(
        "ro.product.marketname",
        "ro.config.marketing_name",
        "ro.product.model.marketname",
        "ro.product.vendor.marketname",
        "ro.vendor.product.marketname",
        "ro.product.odm.marketname",
    )

    /** 对外的唯一入口：拿一个适合展示给用户的设备名。@JvmStatic 供 Java 侧直接 DeviceName.friendly(ctx)。 */
    @JvmStatic
    fun friendly(ctx: Context): String {
        val model = Build.MODEL.orEmpty().trim()
        userVisibleName(ctx)?.let { return it }
        marketPropertyName()?.let { return it }
        mapCode(model)?.let { return it }
        mapCode(Build.DEVICE)?.let { return it }
        mapCode(Build.PRODUCT)?.let { return it }
        return model.ifEmpty { "Android 设备" }
    }

    /** 纯函数，便于单测：代号 → 商品名，查不到返回 null。 */
    fun mapCode(code: String?): String? {
        val key = code?.trim()?.uppercase() ?: return null
        return MARKET_NAMES[key]
    }

    private fun userVisibleName(ctx: Context): String? {
        if (Build.VERSION.SDK_INT < 25) return null
        return try {
            Settings.Global.getString(ctx.contentResolver, Settings.Global.DEVICE_NAME)
                ?.trim()
                ?.takeIf { it.isNotEmpty() && !isRawCode(it) }
        } catch (t: Throwable) {
            null
        }
    }

    private fun marketPropertyName(): String? {
        for (key in MARKET_PROPS) {
            val value = systemProperty(key) ?: continue
            if (!isRawCode(value)) return value
        }
        return null
    }

    /** 部分 ROM 的隐藏 API 不可反射，失败就当没有，继续下一级。 */
    private fun systemProperty(key: String): String? = try {
        val clazz = Class.forName("android.os.SystemProperties")
        val get = clazz.getMethod("get", String::class.java)
        (get.invoke(null, key) as? String)?.trim()?.takeIf { it.isNotEmpty() }
    } catch (t: Throwable) {
        null
    }

    /**
     * 用户可读名不该是机型代号本身。部分 ROM 的蓝牙名是「HUAWEI DUB-AL00」这种
     * 「品牌 + 代号」组合，只做全等比较仍会把代号露给用户，所以代号出现在名字里也算原始代号。
     * 长度下限 4 是为了避免 PRODUCT 这种两三位缩写误伤正常设备名。
     */
    private fun isRawCode(name: String): Boolean {
        val n = name.uppercase()
        return listOf(Build.MODEL, Build.DEVICE, Build.PRODUCT)
            .map { it.orEmpty().uppercase() }
            .filter { it.length >= 4 }
            .any { n == it || n.contains(it) }
    }
}
