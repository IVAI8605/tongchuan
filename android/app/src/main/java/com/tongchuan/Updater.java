package com.tongchuan;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.security.MessageDigest;
import java.util.Locale;

/**
 * 软件内更新（安卓侧）：查 GitHub Release、下载 APK、校验 SHA-256。
 *
 * 为什么不走 JNI 让 Rust 一起做：安卓还要处理「下载到缓存 → FileProvider → 系统安装器 →
 * 未知来源授权」，这一整段本来就是平台 API 的事；网络这层用平台自带的 HttpURLConnection
 * 不引新依赖（本项目一直坚持离线可构建）。版本判断/资产匹配的规则与 Rust 侧
 * `crates/tc-core/src/update.rs` 保持一致，改规则时两边一起改。
 */
public final class Updater {

    /** 公开仓的 latest 接口；与 Rust 侧同一地址。 */
    public static final String API =
            "https://api.github.com/repos/IVAI8605/tongchuan/releases/latest";
    public static final String RELEASES_PAGE = "https://github.com/IVAI8605/tongchuan/releases";

    private static final int CONNECT_TIMEOUT_MS = 8000;
    private static final int READ_TIMEOUT_MS = 20000;

    private Updater() {}

    /** 一次检查的结果。只有 APK 资产会被填充。 */
    public static final class Release {
        public String version = "";
        public String notes = "";
        public String page = RELEASES_PAGE;
        public String mirror = "";
        public String assetName = "";
        public String assetUrl = "";
        public String sha256 = "";
        public long size = 0;

        public boolean hasAsset() {
            return !assetUrl.isEmpty() && !sha256.isEmpty();
        }
    }

    public interface Progress {
        void onProgress(long done, long total);
    }

    /** 取消标记：下载循环每读一块检查一次。 */
    public interface Cancel {
        boolean isCancelled();
    }

    /**
     * 检查最新版本。返回 null 表示最新发布是预发布版（不提示）。
     * 网络/解析错误抛 IOException，由控制器翻译成用户可读文案。
     */
    public static Release check() throws IOException {
        HttpURLConnection conn = null;
        try {
            conn = open(API);
            int code = conn.getResponseCode();
            if (code != 200) {
                throw new IOException(code == 403 || code == 429
                        ? "更新服务器限制访问（HTTP " + code + "），请稍后再试或走备用下载"
                        : "更新服务器返回 HTTP " + code);
            }
            String body = readAll(conn.getInputStream());
            JSONObject o = new JSONObject(body);
            if (o.optBoolean("draft", false)) {
                throw new IOException("最新发布是草稿");
            }
            if (o.optBoolean("prerelease", false)) {
                return null;
            }
            Release r = new Release();
            String tag = o.optString("tag_name", "");
            r.version = stripV(tag);
            if (r.version.isEmpty()) {
                throw new IOException("更新信息缺少版本号");
            }
            r.notes = o.optString("body", "");
            String page = o.optString("html_url", "");
            if (!page.isEmpty()) {
                r.page = page;
            }
            JSONArray assets = o.optJSONArray("assets");
            if (assets != null) {
                for (int i = 0; i < assets.length(); i++) {
                    JSONObject a = assets.optJSONObject(i);
                    if (a == null) {
                        continue;
                    }
                    String name = a.optString("name", "");
                    if (!name.toLowerCase(Locale.ROOT).endsWith(".apk")) {
                        continue;
                    }
                    r.assetName = name;
                    r.assetUrl = a.optString("browser_download_url", "");
                    r.size = a.optLong("size", 0);
                    String digest = a.optString("digest", "");
                    if (digest.startsWith("sha256:")) {
                        r.sha256 = digest.substring(7).toLowerCase(Locale.ROOT);
                    }
                    break;
                }
            }
            r.mirror = mirrorFromNotes(r.notes);
            return r;
        } catch (IOException e) {
            throw e;
        } catch (Exception e) {
            throw new IOException("更新信息解析失败：" + e.getMessage());
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    /**
     * 下载到 `dir` 并校验。先写 `.part`，长度和摘要都对才改名；失败或取消会删掉临时文件。
     */
    public static File download(Release r, File dir, Progress progress, Cancel cancel)
            throws IOException {
        if (r == null || !r.hasAsset()) {
            throw new IOException("这个版本没有提供可校验的 APK，请用备用下载链接手动安装");
        }
        if (!dir.exists() && !dir.mkdirs()) {
            throw new IOException("建下载目录失败");
        }
        String name = safeName(r.assetName);
        File finalFile = new File(dir, name);
        File part = new File(dir, "." + name + ".part");
        if (part.exists() && !part.delete()) {
            throw new IOException("旧的临时文件删不掉");
        }
        HttpURLConnection conn = null;
        MessageDigest md;
        try {
            md = MessageDigest.getInstance("SHA-256");
        } catch (Exception e) {
            throw new IOException("系统缺少 SHA-256：" + e.getMessage());
        }
        long done = 0;
        try {
            conn = open(r.assetUrl);
            int code = conn.getResponseCode();
            if (code != 200) {
                throw new IOException("下载失败：HTTP " + code);
            }
            long total = r.size > 0 ? r.size : conn.getContentLengthLong();
            progress.onProgress(0, total);
            try (InputStream in = conn.getInputStream();
                 FileOutputStream out = new FileOutputStream(part)) {
                byte[] buf = new byte[64 * 1024];
                int n;
                long lastReport = 0;
                while ((n = in.read(buf)) >= 0) {
                    if (cancel != null && cancel.isCancelled()) {
                        throw new IOException("已取消");
                    }
                    out.write(buf, 0, n);
                    md.update(buf, 0, n);
                    done += n;
                    if (done - lastReport >= 256 * 1024) {
                        lastReport = done;
                        progress.onProgress(done, total);
                    }
                }
                out.flush();
            }
            if (r.size > 0 && done != r.size) {
                throw new IOException("下载不完整：期望 " + r.size + " 字节，实际 " + done);
            }
            String got = hex(md.digest());
            if (!got.equals(r.sha256)) {
                throw new IOException("安装包校验失败（sha256 不一致），已丢弃。可能被篡改或下载被截断。");
            }
            if (finalFile.exists() && !finalFile.delete()) {
                throw new IOException("旧安装包删不掉");
            }
            if (!part.renameTo(finalFile)) {
                throw new IOException("保存安装包失败");
            }
            progress.onProgress(done, done);
            return finalFile;
        } catch (IOException e) {
            //noinspection ResultOfMethodCallIgnored
            part.delete();
            throw e;
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    private static HttpURLConnection open(String url) throws IOException {
        HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
        c.setConnectTimeout(CONNECT_TIMEOUT_MS);
        c.setReadTimeout(READ_TIMEOUT_MS);
        c.setRequestProperty("User-Agent", "tongchuan/" + versionHint());
        c.setRequestProperty("Accept", "application/vnd.github+json");
        c.setRequestProperty("Accept-Encoding", "identity");
        c.setInstanceFollowRedirects(true);
        return c;
    }

    /** UA 里带个版本号更礼貌；拿不到就只写名字（控制器会传真实版本给界面）。 */
    private static String versionHint() {
        return "android";
    }

    private static String readAll(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[16 * 1024];
        int n;
        int total = 0;
        while ((n = in.read(buf)) >= 0) {
            total += n;
            if (total > 4 * 1024 * 1024) {
                throw new IOException("更新信息过大");
            }
            out.write(buf, 0, n);
        }
        return out.toString("UTF-8");
    }

    static String stripV(String tag) {
        String s = tag == null ? "" : tag.trim();
        if (s.startsWith("v") || s.startsWith("V")) {
            s = s.substring(1);
        }
        return s;
    }

    /**
     * 比较三段数字版本：a<b 返回 -1，相等 0，a>b 返回 1。
     * 解析不了的一段按 0 处理（宁可「看起来相等」也不误报更新）。
     */
    public static int compareVersion(String a, String b) {
        int[] x = parseVersion(a);
        int[] y = parseVersion(b);
        for (int i = 0; i < 3; i++) {
            if (x[i] != y[i]) {
                return x[i] < y[i] ? -1 : 1;
            }
        }
        return 0;
    }

    static int[] parseVersion(String v) {
        int[] out = new int[3];
        String s = stripV(v);
        // 预发布后缀（1.7.0-beta.1）只比较数字部分
        int dash = s.indexOf('-');
        if (dash >= 0) {
            s = s.substring(0, dash);
        }
        String[] parts = s.split("\\.");
        for (int i = 0; i < 3 && i < parts.length; i++) {
            try {
                out[i] = Integer.parseInt(parts[i].trim());
            } catch (NumberFormatException e) {
                out[i] = 0;
            }
        }
        return out;
    }

    /** 从 Release 正文里找 123 网盘分享链接，规则与 Rust 侧一致。 */
    static String mirrorFromNotes(String notes) {
        if (notes == null || notes.isEmpty()) {
            return "";
        }
        int from = 0;
        while (true) {
            int idx = notes.indexOf("http", from);
            if (idx < 0) {
                return "";
            }
            String rest = notes.substring(idx);
            if (!(rest.startsWith("http://") || rest.startsWith("https://"))) {
                from = idx + 4;
                continue;
            }
            int end = rest.length();
            for (int i = 0; i < rest.length(); i++) {
                char c = rest.charAt(i);
                if (Character.isWhitespace(c) || "\"'<>`()[]{},;，。；）】|".indexOf(c) >= 0) {
                    end = i;
                    break;
                }
            }
            String token = rest.substring(0, end);
            while (!token.isEmpty() && "*`,;).，。；".indexOf(token.charAt(token.length() - 1)) >= 0) {
                token = token.substring(0, token.length() - 1);
            }
            String lower = token.toLowerCase(Locale.ROOT);
            if (lower.contains("123pan.com") || lower.contains("123865.com")
                    || lower.contains("123684.com") || lower.contains("123912.com")) {
                return token;
            }
            from = idx + 4;
        }
    }

    private static String safeName(String assetName) throws IOException {
        String n = assetName == null ? "" : assetName;
        int slash = Math.max(n.lastIndexOf('/'), n.lastIndexOf('\\'));
        if (slash >= 0) {
            n = n.substring(slash + 1);
        }
        if (n.isEmpty() || n.equals(".") || n.equals("..") || n.indexOf('\0') >= 0) {
            throw new IOException("安装包文件名不合法");
        }
        return n;
    }

    private static String hex(byte[] b) {
        StringBuilder sb = new StringBuilder(b.length * 2);
        for (byte x : b) {
            sb.append(String.format(Locale.ROOT, "%02x", x & 0xff));
        }
        return sb.toString();
    }

    /** 读取文件 SHA-256（测试与排障用）。 */
    static String sha256Of(File f) throws IOException {
        try (FileInputStream in = new FileInputStream(f)) {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) >= 0) {
                md.update(buf, 0, n);
            }
            return hex(md.digest());
        } catch (IOException e) {
            throw e;
        } catch (Exception e) {
            throw new IOException(e.getMessage());
        }
    }
}
