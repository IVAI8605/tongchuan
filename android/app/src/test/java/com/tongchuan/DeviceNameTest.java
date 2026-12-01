package com.tongchuan;

import org.junit.Test;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNull;

/** 设备名映射表（v1.8.0）：只测纯函数，避免依赖真机 Build 字段。 */
public class DeviceNameTest {
    @Test
    public void enjoy9VariantsMapToMarketName() {
        assertEquals("华为畅享 9", DeviceName.INSTANCE.mapCode("DUB-AL00"));
        assertEquals("华为畅享 9", DeviceName.INSTANCE.mapCode("dub-lx1"));
    }

    @Test
    public void unknownCodeReturnsNull() {
        assertNull(DeviceName.INSTANCE.mapCode("NOT-A-MODEL"));
        assertNull(DeviceName.INSTANCE.mapCode(""));
        assertNull(DeviceName.INSTANCE.mapCode(null));
    }
}
