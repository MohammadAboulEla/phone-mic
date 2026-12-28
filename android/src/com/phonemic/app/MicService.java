package com.phonemic.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.media.audiofx.AcousticEchoCanceler;
import android.media.audiofx.AutomaticGainControl;
import android.media.audiofx.NoiseSuppressor;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.IBinder;
import android.os.PowerManager;

import org.json.JSONObject;

import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Foreground service that captures microphone audio and streams Int16LE PCM over WebSocket,
 * holding a partial wake lock and Wi-Fi lock so streaming survives screen-off.
 */
public final class MicService extends Service {

    public static final String ACTION_START = "com.phonemic.app.START";
    public static final String ACTION_STOP = "com.phonemic.app.STOP";
    public static final String ACTION_SET_BOOST = "com.phonemic.app.SET_BOOST";

    public static final String EXTRA_URL = "url";
    public static final String EXTRA_BOOST = "boost";
    public static final String EXTRA_NS = "ns";
    public static final String EXTRA_AGC = "agc";
    public static final String EXTRA_AEC = "aec";

    private static final String CHANNEL_ID = "phone_mic_channel";
    private static final int NOTIF_ID = 1001;
    private static final int MAX_RECONNECT_MS = 5000;

    public interface StateListener {
        void onStateChanged(boolean running, String status, String stateKind, String info);
        void onLevelChanged(int levelPercent);
    }

    private static volatile StateListener listener;
    private static volatile boolean running = false;
    private static volatile String currentStatus = "Idle";
    private static volatile String currentKind = "idle";
    private static volatile String currentInfo = "";
    private static volatile int currentLevel = 0;

    private final AtomicBoolean active = new AtomicBoolean(false);
    private volatile float boost = 1.0f;
    private volatile boolean optNs = true;
    private volatile boolean optAgc = true;
    private volatile boolean optAec = false;
    private volatile String serverUrl = "";

    private PowerManager.WakeLock wakeLock;
    private WifiManager.WifiLock wifiLock;

    private Thread workerThread;
    private volatile Thread captureThread;
    private volatile WsClient activeWs;
    private volatile AudioRecord activeRecord;
    private NoiseSuppressor noiseSuppressor;
    private AutomaticGainControl autoGain;
    private AcousticEchoCanceler echoCanceler;

    public static void setStateListener(StateListener l) {
        listener = l;
        if (l != null) {
            l.onStateChanged(running, currentStatus, currentKind, currentInfo);
            l.onLevelChanged(currentLevel);
        }
    }

    public static boolean isRunning() {
        return running;
    }

    private static void emitState(boolean isRunning, String status, String kind, String info) {
        running = isRunning;
        currentStatus = status;
        currentKind = kind;
        currentInfo = info;
        StateListener l = listener;
        if (l != null) {
            l.onStateChanged(isRunning, status, kind, info);
        }
    }

    private static void emitLevel(int pct) {
        currentLevel = pct;
        StateListener l = listener;
        if (l != null) {
            l.onLevelChanged(pct);
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public void onCreate() {
        super.onCreate();
        createNotificationChannel();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent == null) {
            return START_NOT_STICKY;
        }
        String action = intent.getAction();
        if (ACTION_STOP.equals(action)) {
            stopStreaming("Idle", "idle", "");
            return START_NOT_STICKY;
        }
        if (ACTION_SET_BOOST.equals(action)) {
            boost = clampBoost(intent.getFloatExtra(EXTRA_BOOST, 1.0f));
            return START_STICKY;
        }
        if (ACTION_START.equals(action)) {
            String url = intent.getStringExtra(EXTRA_URL);
            boost = clampBoost(intent.getFloatExtra(EXTRA_BOOST, 1.0f));
            optNs = intent.getBooleanExtra(EXTRA_NS, true);
            optAgc = intent.getBooleanExtra(EXTRA_AGC, true);
            optAec = intent.getBooleanExtra(EXTRA_AEC, false);

            if (url == null || url.trim().isEmpty()) {
                emitState(false, "Error", "error", "Enter server URL first");
                stopSelf();
                return START_NOT_STICKY;
            }
            serverUrl = url.trim();

            if (!startAsForeground("Connecting...")) {
                emitState(false, "Permission Needed", "error", "Grant microphone permission");
                stopSelf();
                return START_NOT_STICKY;
            }

            if (active.compareAndSet(false, true)) {
                acquireLocks();
                emitState(true, "Connecting", "connecting", "");
                workerThread = new Thread(this::runSessionLoop, "PhoneMicWorker");
                workerThread.start();
            }
            return START_STICKY;
        }
        return START_NOT_STICKY;
    }

    private static float clampBoost(float v) {
        return Math.max(0.5f, Math.min(5.0f, v));
    }

    private boolean startAsForeground(String text) {
        Notification notif = buildNotification(text);
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE);
            } else {
                startForeground(NOTIF_ID, notif);
            }
            return true;
        } catch (SecurityException ex) {
            return false;
        }
    }

    private void updateNotification(String text) {
        NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
        if (nm != null) {
            nm.notify(NOTIF_ID, buildNotification(text));
        }
    }

    private void createNotificationChannel() {
        NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
        if (nm == null) {
            return;
        }
        NotificationChannel ch = new NotificationChannel(
                CHANNEL_ID,
                "Phone Mic",
                NotificationManager.IMPORTANCE_LOW
        );
        ch.setDescription("Keeps microphone streaming active when the screen is off");
        ch.setShowBadge(false);
        nm.createNotificationChannel(ch);
    }

    private Notification buildNotification(String statusText) {
        Intent openIntent = new Intent(this, MainActivity.class);
        openIntent.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        int piFlags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 23) {
            piFlags |= PendingIntent.FLAG_IMMUTABLE;
        }
        PendingIntent contentPi = PendingIntent.getActivity(this, 0, openIntent, piFlags);

        Intent stopIntent = new Intent(this, MicService.class);
        stopIntent.setAction(ACTION_STOP);
        PendingIntent stopPi = PendingIntent.getService(this, 1, stopIntent, piFlags);

        return new Notification.Builder(this, CHANNEL_ID)
                .setContentTitle("Phone Mic")
                .setContentText(statusText)
                .setSmallIcon(R.drawable.ic_mic_notif)
                .setOngoing(true)
                .setContentIntent(contentPi)
                .addAction(new Notification.Action.Builder(null, "Stop", stopPi).build())
                .build();
    }

    private void acquireLocks() {
        try {
            PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
            if (pm != null && wakeLock == null) {
                wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "PhoneMic::AudioLock");
                wakeLock.setReferenceCounted(false);
                wakeLock.acquire();
            }
        } catch (Exception ignored) {
        }

        try {
            WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
            if (wm != null && wifiLock == null) {
                int mode = Build.VERSION.SDK_INT >= 29
                        ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                        : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
                wifiLock = wm.createWifiLock(mode, "PhoneMic::WifiLock");
                wifiLock.setReferenceCounted(false);
                wifiLock.acquire();
            }
        } catch (Exception ignored) {
        }
    }

    private void releaseLocks() {
        try {
            if (wakeLock != null && wakeLock.isHeld()) {
                wakeLock.release();
            }
        } catch (Exception ignored) {
        }
        wakeLock = null;

        try {
            if (wifiLock != null && wifiLock.isHeld()) {
                wifiLock.release();
            }
        } catch (Exception ignored) {
        }
        wifiLock = null;
    }

    private void runSessionLoop() {
        int delayMs = 500;
        String finalStatus = "Idle";
        String finalKind = "idle";
        String finalInfo = "";

        while (active.get()) {
            final boolean[] stopNoReconnect = {false};
            final String[] stopInfo = {""};
            final int[] serverRate = {48000};
            final WsClient ws;

            try {
                ws = WsClient.connect(serverUrl, 5000);
                activeWs = ws;
            } catch (Exception ex) {
                if (!active.get()) {
                    break;
                }
                String msg = ex.getMessage() != null ? ex.getMessage() : "Connection failed";
                emitState(true, "Reconnecting", "connecting", msg);
                updateNotification("Reconnecting...");
                sleepQuietly(delayMs);
                delayMs = Math.min(MAX_RECONNECT_MS, delayMs * 2);
                continue;
            }

            final int currentDelayRef[] = {delayMs};
            try {
                ws.readLoop(new WsClient.Listener() {
                    @Override
                    public void onText(String text) {
                        if (!active.get()) {
                            return;
                        }
                        try {
                            JSONObject obj = new JSONObject(text);
                            String type = obj.optString("type", "");
                            if ("stop".equals(type)) {
                                String reason = obj.optString("reason", "");
                                stopNoReconnect[0] = true;
                                stopInfo[0] = "idle".equals(reason)
                                        ? "Mic stopped after silence"
                                        : "Mic stopped by PC";
                                ws.close();
                                return;
                            }
                            if ("config".equals(type)) {
                                currentDelayRef[0] = 500;
                                serverRate[0] = obj.optInt("sampleRate", 48000);
                                startCaptureIfNeeded(ws, serverRate[0]);
                            }
                        } catch (Exception ex) {
                            emitState(true, "Error", "error", ex.getMessage() != null ? ex.getMessage() : "Audio error");
                        }
                    }

                    @Override
                    public void onClose(int code, String reason) {
                        if (code == 4000 || "idle".equals(reason)) {
                            stopNoReconnect[0] = true;
                            stopInfo[0] = "Mic stopped after silence";
                        }
                    }
                });
            } catch (Exception ex) {
                if (active.get() && !stopNoReconnect[0]) {
                    emitState(true, "Reconnecting", "connecting", ex.getMessage() != null ? ex.getMessage() : "Disconnected");
                }
            } finally {
                ws.close();
                if (activeWs == ws) {
                    activeWs = null;
                }
            }

            delayMs = currentDelayRef[0];
            if (stopNoReconnect[0]) {
                finalInfo = stopInfo[0];
                active.set(false);
                break;
            }
            if (!active.get()) {
                break;
            }

            emitLevel(0);
            emitState(true, "Reconnecting", "connecting", "Connection dropped, retrying...");
            updateNotification("Reconnecting...");
            sleepQuietly(delayMs);
            delayMs = Math.min(MAX_RECONNECT_MS, delayMs * 2);
        }

        teardownAudio();
        releaseLocks();
        emitLevel(0);
        emitState(false, finalStatus, finalKind, finalInfo);
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
    }

    private synchronized void startCaptureIfNeeded(WsClient ws, int requestedRate) {
        if (activeRecord != null) {
            try {
                int rate = activeRecord.getSampleRate();
                JSONObject init = new JSONObject();
                init.put("type", "init");
                init.put("sampleRate", rate);
                ws.sendText(init.toString());
                emitState(true, "Live", "live", rate + " Hz mono PCM");
                updateNotification("Streaming live (" + rate + " Hz)");
            } catch (Exception ignored) {
            }
            return;
        }

        int[] candidates = {requestedRate, 48000, 44100, 16000};
        AudioRecord record = null;
        int chosenRate = 0;

        for (int rate : candidates) {
            if (rate <= 0) {
                continue;
            }
            int minBuf = AudioRecord.getMinBufferSize(
                    rate,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT
            );
            if (minBuf <= 0) {
                continue;
            }
            int frameBytes = (rate / 100) * 2;
            int bufSize = Math.max(minBuf, frameBytes * 8);
            try {
                AudioRecord candidate = new AudioRecord(
                        MediaRecorder.AudioSource.MIC,
                        rate,
                        AudioFormat.CHANNEL_IN_MONO,
                        AudioFormat.ENCODING_PCM_16BIT,
                        bufSize
                );
                if (candidate.getState() == AudioRecord.STATE_INITIALIZED) {
                    record = candidate;
                    chosenRate = rate;
                    break;
                }
                candidate.release();
            } catch (Exception ignored) {
            }
        }

        if (record == null) {
            emitState(true, "Error", "error", "Failed to open microphone");
            return;
        }

        int sessionId = record.getAudioSessionId();
        attachEffects(sessionId);

        activeRecord = record;
        final AudioRecord rec = record;
        final int rate = chosenRate;
        final int chunkSamples = Math.max(160, rate / 100);

        try {
            rec.startRecording();
            JSONObject init = new JSONObject();
            init.put("type", "init");
            init.put("sampleRate", rate);
            ws.sendText(init.toString());
            emitState(true, "Live", "live", rate + " Hz mono PCM");
            updateNotification("Streaming live (" + rate + " Hz)");
        } catch (Exception ex) {
            teardownAudio();
            emitState(true, "Error", "error", ex.getMessage() != null ? ex.getMessage() : "Failed to start audio");
            return;
        }

        Thread t = new Thread(() -> captureLoop(rec, chunkSamples), "PhoneMicCapture");
        captureThread = t;
        t.start();
    }

    private void attachEffects(int sessionId) {
        try {
            if (NoiseSuppressor.isAvailable()) {
                noiseSuppressor = NoiseSuppressor.create(sessionId);
                if (noiseSuppressor != null) {
                    noiseSuppressor.setEnabled(optNs);
                }
            }
        } catch (Exception ignored) {
        }
        try {
            if (AutomaticGainControl.isAvailable()) {
                autoGain = AutomaticGainControl.create(sessionId);
                if (autoGain != null) {
                    autoGain.setEnabled(optAgc);
                }
            }
        } catch (Exception ignored) {
        }
        try {
            if (AcousticEchoCanceler.isAvailable()) {
                echoCanceler = AcousticEchoCanceler.create(sessionId);
                if (echoCanceler != null) {
                    echoCanceler.setEnabled(optAec);
                }
            }
        } catch (Exception ignored) {
        }
    }

    private void captureLoop(AudioRecord rec, int chunkSamples) {
        short[] samples = new short[chunkSamples];
        byte[] bytes = new byte[chunkSamples * 2];
        long lastUiMs = 0;

        while (active.get() && activeRecord == rec) {
            int read = rec.read(samples, 0, samples.length);
            if (read <= 0) {
                continue;
            }

            float g = boost;
            double sumSq = 0.0;
            for (int i = 0; i < read; i++) {
                float scaled = samples[i] * g;
                int v = Math.round(scaled);
                if (v > 32767) {
                    v = 32767;
                } else if (v < -32768) {
                    v = -32768;
                }
                bytes[i * 2] = (byte) (v & 0xFF);
                bytes[i * 2 + 1] = (byte) ((v >> 8) & 0xFF);
                double norm = v / 32768.0;
                sumSq += norm * norm;
            }

            WsClient ws = activeWs;
            if (ws != null) {
                try {
                    ws.sendBinary(bytes, 0, read * 2);
                } catch (Exception ignored) {
                    // Worker loop handles reconnection when the socket closes.
                }
            }

            long now = System.currentTimeMillis();
            if (now - lastUiMs >= 65) {
                lastUiMs = now;
                double rms = Math.sqrt(sumSq / read);
                int pct = Math.min(100, (int) Math.round(rms * 350.0));
                emitLevel(pct);
            }
        }
    }

    private synchronized void teardownAudio() {
        AudioRecord rec = activeRecord;
        activeRecord = null;
        if (rec != null) {
            try {
                rec.stop();
            } catch (Exception ignored) {
            }
            try {
                rec.release();
            } catch (Exception ignored) {
            }
        }

        if (noiseSuppressor != null) {
            try {
                noiseSuppressor.release();
            } catch (Exception ignored) {
            }
            noiseSuppressor = null;
        }
        if (autoGain != null) {
            try {
                autoGain.release();
            } catch (Exception ignored) {
            }
            autoGain = null;
        }
        if (echoCanceler != null) {
            try {
                echoCanceler.release();
            } catch (Exception ignored) {
            }
            echoCanceler = null;
        }
    }

    private void stopStreaming(String status, String kind, String info) {
        active.set(false);
        WsClient ws = activeWs;
        if (ws != null) {
            ws.sendClose(1000, "user_stop");
        }
        teardownAudio();
        releaseLocks();
        emitLevel(0);
        emitState(false, status, kind, info);
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
    }

    private static void sleepQuietly(long ms) {
        try {
            Thread.sleep(ms);
        } catch (InterruptedException ignored) {
        }
    }

    @Override
    public void onDestroy() {
        active.set(false);
        WsClient ws = activeWs;
        if (ws != null) {
            ws.close();
        }
        teardownAudio();
        releaseLocks();
        emitLevel(0);
        if (running) {
            emitState(false, "Idle", "idle", "");
        }
        super.onDestroy();
    }
}
