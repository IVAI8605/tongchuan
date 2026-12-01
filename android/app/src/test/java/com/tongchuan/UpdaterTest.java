package com.tongchuan;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

/**
 * 更新模块里纯逻辑的单元测试（不联网、不碰 Android framework）。
 * 版本比较与 123 网盘链接解析的规则必须与 Rust 侧 update.rs 保持一致。
 */
public class UpdaterTest {

    @Test
    public void comparesVersionsNumerically() {
        assertTrue(Updater.compareVersion("1.6.3", "1.7.0") < 0);
        assertTrue(Updater.compareVersion("1.10.0", "1.9.9") > 0);
        assertTrue(Updater.compareVersion("2.0.0", "1.99.99") > 0);
        assertEquals(0, Updater.compareVersion("v1.7.0", "1.7.0"));
        assertEquals(0, Updater.compareVersion("1.7", "1.7.0"));
        // 预发布后缀只比较数字段
        assertTrue(Updater.compareVersion("1.7.0-beta.1", "1.7.0") == 0);
    }

    @Test
    public void parsesThreePartVersionsLeniently() {
        int[] v = Updater.parseVersion("v1.7.3");
        assertEquals(1, v[0]);
        assertEquals(7, v[1]);
        assertEquals(3, v[2]);
        int[] bad = Updater.parseVersion("abc");
        assertEquals(0, bad[0]);
    }

    @Test
    public void finds123panMirrorInNotes() {
        String notes = "说明\n\n123 网盘：https://www.123pan.com/s/abcd-1234";
        assertEquals("https://www.123pan.com/s/abcd-1234", Updater.mirrorFromNotes(notes));
        assertEquals(
                "https://www.123pan.com/s/xyz",
                Updater.mirrorFromNotes("备用：**https://www.123pan.com/s/xyz**"));
    }

    @Test
    public void ignoresNotesWithoutMirror() {
        assertEquals("", Updater.mirrorFromNotes("只有 GitHub https://github.com/x/y"));
        assertEquals("", Updater.mirrorFromNotes(""));
    }

    @Test
    public void stripsLeadingV() {
        assertEquals("1.7.0", Updater.stripV("v1.7.0"));
        assertEquals("1.7.0", Updater.stripV("V1.7.0"));
        assertEquals("1.7.0", Updater.stripV(" 1.7.0 "));
    }
}
