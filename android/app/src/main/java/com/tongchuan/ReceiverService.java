package com.tongchuan;

import android.media.RingtoneManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.File;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * 常驻接收服务。用 connectedDevice 类型的前台服务，避免 dataSync 在 Android 15 上
 * 「24 小时累计 6 小时」的硬上限；通知常驻但可以被系统折叠。
 * 接收落点先用应用外部私有目录（不需要任何授权、也不会混进相册），
 * 让用户可以自己选目录的 SAF 方案在下一步接。
 */
public class ReceiverService extends Service {

    private static final String TAG = "通传";
    private static final String CHANNEL_ID = "receiver";
    private static final String CHANNEL_ARRIVED = "arrived";
    private static final int NOTIFICATION_ID = 1001;
    private static final int ARRIVED_ID_BASE = 2000;
    private static final AtomicInteger arrivedSeq = new AtomicInteger(0);
    public static final String ACTION_STOP = "com.tongchuan.STOP";
    public static final String ACTION_RESTART = "com.tongchuan.RESTART";

    private static volatile ReceiverService alive;
    private static volatile String lastError = "";
    /** 原生接收端是否真的绑定成功。服务活着 ≠ 端口在听——UI 必须按这个判断。 */
    private static volatile boolean ready = false;

    private long handle = -1;
    /** 串行化「启动/停止」：避免启动途中点停止时 onDestroy 读到 handle=-1 跳过 stop，
     *  随后后台线程又把 handle 写成新句柄且无人再停 → 28718 一直被占（「已停止却还在听」）。 */
    private final Object recvLock = new Object();
    private int recvGeneration = 0;
    /** 端口被占用等瞬时失败时按退避重试；不重试就只能等用户手动杀进程 */
    private final Handler retryHandler = new Handler(Looper.getMainLooper());
    private int retryAttempt = 0;
    private static final int RETRY_MAX = 6;
    /** 常驻期间持有的两把保活锁；见 acquireKeepAliveLocks 里的取舍说明 */
    private WifiManager.WifiLock wifiLock;
    private PowerManager.WakeLock cpuLock;

    public static boolean isRunning() {
        return alive != null;
    }

    /** 服务进程在跑，且原生接收端已成功监听 28718。 */
    public static boolean isReceiverReady() {
        return alive != null && ready;
    }

    public static String lastError() {
        return lastError;
    }

    /**
     * 身份与信任库共用一个目录（identity.cer/key + trust.jsonl）。
     * 接收线程里的门禁和界面的「待确认/已信任」必须读同一份，否则批了也放不进来。
     */
    public static File identityDir(Context ctx) {
        return new File(ctx.getFilesDir(), "identity");
    }

    public static void start(Context ctx) {
        Intent i = new Intent(ctx, ReceiverService.class);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            ctx.startForegroundService(i);
        } else {
            ctx.startService(i);
        }
    }

    /** 落点改了要换配置重开接收端；走 startService 重入，避免 stop 后立刻 start 的竞态。 */
    public static void restart(Context ctx) {
        Intent i = new Intent(ctx, ReceiverService.class);
        i.setAction(ACTION_RESTART);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            ctx.startForegroundService(i);
        } else {
            ctx.startService(i);
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        alive = this;
        createChannel();
        startForeground(NOTIFICATION_ID, buildNotification("正在等待接收"));
        acquireKeepAliveLocks();
        // 原生起接收端（bind 端口、建 TLS）可能因端口被占而阻塞/重试，放主线程会卡 UI 甚至 ANR。
        // 移到后台线程；通知更新是线程安全的。
        new Thread(this::launchReceiver, "tc-recv-start").start();
        // 顺手清理 7 天前的「分享到通传」缓存副本：成功发送的副本以前永不删除。
        // 放后台线程，别拖慢服务启动。
        new Thread(() -> Dest.prunePickCache(this, 7L * 24 * 3600 * 1000), "tc-cache-prune").start();
        // v1.6.3：截图自动发送默认关，只有用户在设置里显式打开才监听。
        ScreenshotWatcher.start(this);
    }

    /**
     * 实测：锁屏静置 30 分钟进入 Doze 后，电脑投递直接连接超时，文件送不进来。
     * 原因是深睡时系统把 Wi-Fi 挂起、并把设备切进 IDLE，监听端口对外不可达。
     *
     * WifiLock 让网卡不做省电休眠，PARTIAL_WAKE_LOCK 让设备不进入 Doze——
     * 只有两者同时持有才能保证「随时能收到」。代价是常驻耗电会上升，
     * 这是文件接收工具必须付的成本；停止接收时立即释放，不长期占用。
     */
    private void acquireKeepAliveLocks() {
        try {
            WifiManager wm = (WifiManager) getApplicationContext()
                    .getSystemService(Context.WIFI_SERVICE);
            if (wm != null) {
                wifiLock = wm.createWifiLock(
                        WifiManager.WIFI_MODE_FULL_HIGH_PERF, "tongchuan:receiver");
                // 不做引用计数：服务只获取一次，避免多取少放导致锁泄漏
                wifiLock.setReferenceCounted(false);
                wifiLock.acquire();
            }
        } catch (Exception e) {
            // 拿不到锁不能影响接收本身，退化成原来的行为并留日志
            Log.e(TAG, "WifiLock 获取失败", e);
            wifiLock = null;
        }
        try {
            PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
            if (pm != null) {
                cpuLock = pm.newWakeLock(
                        PowerManager.PARTIAL_WAKE_LOCK, "tongchuan:receiver");
                cpuLock.setReferenceCounted(false);
                cpuLock.acquire();
            }
        } catch (Exception e) {
            Log.e(TAG, "PARTIAL_WAKE_LOCK 获取失败", e);
            cpuLock = null;
        }
    }

    private void releaseKeepAliveLocks() {
        if (cpuLock != null) {
            if (cpuLock.isHeld()) {
                cpuLock.release();
            }
            cpuLock = null;
        }
        if (wifiLock != null) {
            if (wifiLock.isHeld()) {
                wifiLock.release();
            }
            wifiLock = null;
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            stopSelf();
            return START_NOT_STICKY;
        }
        if (intent != null && ACTION_RESTART.equals(intent.getAction())) {
            synchronized (recvLock) {
                recvGeneration++;
            }
            new Thread(this::launchReceiver, "tc-recv-restart").start();
            return START_STICKY;
        }
        // 被系统回收后重新拉起时，说明我们本来就该常驻
        return START_STICKY;
    }

    /** 起（或重起）原生接收端，配置每次重新拼，保证落点改动立即生效。 */
    private void launchReceiver() {
        retryHandler.removeCallbacksAndMessages(null);
        int myGen;
        synchronized (recvLock) {
            myGen = recvGeneration;
            retryAttempt = 0;
            ready = false;
            if (handle >= 0) {
                TcNative.stopReceiver(handle);
                handle = -1;
            }
        }
        long h = TcNative.startReceiver(buildConfig().toString());
        synchronized (recvLock) {
            // 期间被停止/重启过（代次变了），或服务已销毁：本次启动作废，立刻回收刚建的原生接收端
            if (myGen != recvGeneration || alive == null) {
                if (h >= 0) {
                    TcNative.stopReceiver(h);
                }
                return;
            }
            handle = h;
        }
        if (h < 0) {
            lastError = "启动失败：配置非法或端口 28718 被占用";
            Log.e(TAG, lastError);
            updateNotification(lastError);
            scheduleRetry(myGen);
        } else {
            lastError = "";
            retryAttempt = 0;
            ready = true;
            updateNotification("正在等待接收");
        }
    }

    /**
     * 端口被上次残留的连接、或同进程另一个接收端短暂占住时，第一次 bind 会失败。
     * 旧实现只试一次就把服务留在「活着但没在听」的状态，界面还显示「运行中」，
     * 用户只能杀进程（2026-11-28 真机复现：手机在列表里消失、28718 连不上）。
     * 这里按 2s 间隔最多试 6 次；仍失败就把错误留在界面上，不再假装正常。
     */
    private void scheduleRetry(final int gen) {
        if (retryAttempt >= RETRY_MAX) {
            return;
        }
        retryAttempt++;
        retryHandler.postDelayed(() -> {
            synchronized (recvLock) {
                if (alive == null || gen != recvGeneration) {
                    return;
                }
            }
            // 原生启动（身份加载、TLS 配置、建目录）在外部存储上可能慢，
            // 放主线程会卡 UI 甚至 ANR —— 与 launchReceiver 同口径丢后台线程。
            new Thread(() -> {
                long h = TcNative.startReceiver(buildConfig().toString());
                synchronized (recvLock) {
                    if (gen != recvGeneration || alive == null) {
                        if (h >= 0) {
                            TcNative.stopReceiver(h);
                        }
                        return;
                    }
                    handle = h;
                }
                if (h >= 0) {
                    lastError = "";
                    retryAttempt = 0;
                    ready = true;
                    updateNotification("正在等待接收");
                } else if (retryAttempt < RETRY_MAX) {
                    scheduleRetry(gen);
                } else {
                    lastError = "启动失败：端口 28718 一直被占用，请关掉占用它的应用或重启手机";
                    updateNotification(lastError);
                }
            }, "tc-recv-retry").start();
        }, 2000);
    }

    @Override
    public void onDestroy() {
        long h;
        synchronized (recvLock) {
            // 提升代次：任何在途的 launchReceiver 完成后会看到代次不符而自行回收句柄
            recvGeneration++;
            ready = false;
            h = handle;
            handle = -1;
        }
        retryHandler.removeCallbacksAndMessages(null);
        ScreenshotWatcher.stop();
        if (h >= 0) {
            TcNative.stopReceiver(h);
        }
        // 用户停止接收或系统回收服务时必须放锁，否则会一直拖着网卡和 CPU
        releaseKeepAliveLocks();
        alive = null;
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private JSONObject buildConfig() {
        File dest = Dest.current(this);
        JSONObject o = new JSONObject();
        try {
            o.put("alias", "手机-" + DeviceName.friendly(this));
            o.put("listen", "0.0.0.0:28718");
            o.put("manage", "127.0.0.1:28719");
            o.put("destination", dest.getAbsolutePath());
            o.put("identity_dir", identityDir(this).getAbsolutePath());
            o.put("log_dir", new File(getFilesDir(), "logs").getAbsolutePath());
            o.put("queue_dir", new File(getFilesDir(), "queue").getAbsolutePath());
            o.put("log_days", 2);
            // 接收端并行流数：实测 2.4G Wi-Fi（72Mbps）单流就能跑满链路，多流不再提速，
            // 反而增加 CPU 与发热，所以手机接收端保持单流。桌面/NAS 端仍按各自配置开多流。
            o.put("streams", 1);
            // 信任模式跟「安全功能」开关联动：设置页写的是「未批准的电脑一律拒绝」，
            // 以前这里却硬编码 open（同网段谁都能推文件），文案与实际相反，误导用户。
            // 现在：安全功能开 → closed（需配对/批准）；关 → open（免配对，图省事）。
            boolean secure = getSharedPreferences(Dest.PREFS, MODE_PRIVATE)
                    .getBoolean("security_enabled", false);
            o.put("auto_accept", true);
            o.put("trust_mode", secure ? "closed" : "open");
            JSONArray allow = new JSONArray();
            allow.put(dest.getAbsolutePath());
            o.put("allow", allow);
        } catch (Exception e) {
            Log.e(TAG, "拼配置失败", e);
        }
        return o;
    }

    /**
     * Rust 接收线程在会话结束时回调（不是 Java 线程，所以 JNI 那边会先 attach 到 JVM）。
     * 用事件回调而不是轮询状态，是为了不让常驻服务为了「有没有新文件」周期性唤醒 CPU。
     * v0.12：infoJson 带跳过数、落点根目录与来源设备，通知与「最近接收」共用这一份口径。
     */
    public static void onTransfer(long files, long bytes, boolean interrupted, boolean verified,
                                  String infoJson) {
        ReceiverService s = alive;
        if (s == null) {
            return; // 服务已停，收尾通知无处可发，静默忽略
        }
        // v1.1.0：记录一次接收完成（数量/字节/校验/中断/来源/落点根名），供事后审计
        try {
            JSONObject e = new JSONObject();
            e.put("files", files);
            e.put("bytes", bytes);
            e.put("verified", verified);
            e.put("interrupted", interrupted);
            JSONObject o = new JSONObject(infoJson == null ? "{}" : infoJson);
            e.put("device", o.optString("device", ""));
            e.put("skipped", o.optLong("skipped"));
            JSONArray arr = o.optJSONArray("roots");
            StringBuilder rs = new StringBuilder();
            if (arr != null) {
                for (int i = 0; i < arr.length(); i++) {
                    if (i > 0) {
                        rs.append(",");
                    }
                    rs.append(arr.optString(i));
                }
            }
            e.put("roots", rs.toString());
            OpsLog.append(s, "recv_done", e);
        } catch (Exception ignored) {
        }
        try {
            s.showArrived(files, bytes, interrupted, verified, infoJson);
        } catch (Exception e) {
            // 回调与「停止常驻」几乎同时时，服务可能已 onDestroy；个别机型对已销毁 Service
            // 取系统服务会抛 IllegalStateException，兜住避免收尾把进程带崩（通知丢失可接受）。
            Log.w(TAG, "送达通知发送失败（服务可能已停止）", e);
        }
    }

    /** 另开一条渠道：常驻通知是 LOW（不响），送达通知要 DEFAULT（响一下但不能亮屏）。 */
    private void showArrived(long files, long bytes, boolean interrupted, boolean verified,
                             String infoJson) {
        long skipped = 0;
        String device = "";
        StringBuilder roots = new StringBuilder();
        try {
            JSONObject o = new JSONObject(infoJson == null ? "{}" : infoJson);
            skipped = o.optLong("skipped");
            device = o.optString("device", "");
            JSONArray arr = o.optJSONArray("roots");
            if (arr != null) {
                for (int i = 0; i < arr.length(); i++) {
                    if (i > 0) {
                        roots.append("、");
                    }
                    roots.append(arr.optString(i));
                }
            }
        } catch (Exception ignored) {
            // 解析失败不影响通知：少几项说明也比不响强
        }

        NotificationManager nm = getSystemService(NotificationManager.class);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            NotificationChannel ch = nm.getNotificationChannel(CHANNEL_ARRIVED);
            if (ch == null) {
                ch = new NotificationChannel(
                        CHANNEL_ARRIVED, "收到文件", NotificationManager.IMPORTANCE_DEFAULT);
                // 重要性一旦创建就不能由应用改，这里一次定型：会响一声、不弹横幅、不亮屏
                ch.setDescription("文件送达时响一下，不亮屏");
                ch.enableVibration(false);
                Uri sound = RingtoneManager.getDefaultUri(RingtoneManager.TYPE_NOTIFICATION);
                ch.setSound(sound, new android.media.AudioAttributes.Builder()
                        .setUsage(android.media.AudioAttributes.USAGE_NOTIFICATION)
                        .setContentType(android.media.AudioAttributes.CONTENT_TYPE_SONIFICATION)
                        .build());
                nm.createNotificationChannel(ch);
            }
        }

        String title = interrupted ? "通传：传输中断，可续传" : "通传：已收到 " + files + " 个文件";
        StringBuilder text = new StringBuilder();
        text.append(interrupted
                ? "已收 " + humanSize(bytes) + "，下次会自动从断点继续"
                : humanSize(bytes) + (verified ? " · 校验通过" : " · 校验未通过"));
        // v0.12：跳过数与发送侧同口径，用户能看出「这次实际新收了几个」
        if (skipped > 0) {
            text.append(" · 跳过 ").append(skipped).append(" 个");
        }
        if (roots.length() > 0) {
            text.append(" · 存入 ").append(roots);
        }
        if (!device.isEmpty()) {
            text.append(" · 来自 ").append(device);
        }
        // 「最近接收」展开页要看同一份结果：落点是相对接收目录的根目录名，不写具体文件
        getSharedPreferences(Dest.PREFS, MODE_PRIVATE).edit()
                .putString("last_recv", device + "|" + roots + "|" + skipped + "|"
                        + files + "|" + bytes + "|" + (verified ? "1" : "0")
                        + "|" + (interrupted ? "1" : "0"))
                .apply();

        Intent open = new Intent(this, MainActivity.class);
        PendingIntent pi = PendingIntent.getActivity(this, ARRIVED_ID_BASE, open,
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification n = new Notification.Builder(this,
                Build.VERSION.SDK_INT >= Build.VERSION_CODES.O ? CHANNEL_ARRIVED : CHANNEL_ID)
                .setContentTitle(title)
                .setContentText(text.toString())
                .setSmallIcon(R.drawable.ic_launcher)
                .setContentIntent(pi)
                .setAutoCancel(true)
                .build();
        // 每条送达用自己的 ID：连投多次能各自响一下，且点开一条不会把其它条一起消掉
        nm.notify(ARRIVED_ID_BASE + arrivedSeq.incrementAndGet(), n);
    }

    private static String humanSize(long n) {
        if (n < 1024) {
            return n + " B";
        }
        if (n < 1024L * 1024) {
            return String.format("%.1f KB", n / 1024.0);
        }
        if (n < 1024L * 1024 * 1024) {
            return String.format("%.1f MB", n / 1048576.0);
        }
        return String.format("%.2f GB", n / 1073741824.0);
    }

    private void createChannel() {
        NotificationManager nm = getSystemService(NotificationManager.class);
        NotificationChannel ch = new NotificationChannel(
                CHANNEL_ID, "接收服务", NotificationManager.IMPORTANCE_LOW);
        ch.setShowBadge(false);
        nm.createNotificationChannel(ch);
    }

    private Notification buildNotification(String text) {
        Intent open = new Intent(this, MainActivity.class);
        PendingIntent pi = PendingIntent.getActivity(
                this, 0, open, PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Builder(this, CHANNEL_ID)
                .setContentTitle("通传")
                .setContentText(text)
                .setSmallIcon(R.drawable.ic_launcher)
                .setContentIntent(pi)
                .setOngoing(true)
                .build();
    }

    private void updateNotification(String text) {
        NotificationManager nm = getSystemService(NotificationManager.class);
        nm.notify(NOTIFICATION_ID, buildNotification(text));
    }
}


