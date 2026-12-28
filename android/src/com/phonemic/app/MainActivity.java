package com.phonemic.app;

import android.Manifest;
import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.content.res.ColorStateList;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.PowerManager;
import android.provider.Settings;
import android.view.View;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ProgressBar;
import android.widget.SeekBar;
import android.widget.TextView;

import java.util.Locale;

/**
 * Minimal single-screen controller for connecting/disconnecting MicService
 * with optional auto-connect on launch and collapsible settings.
 */
public final class MainActivity extends Activity implements MicService.StateListener {

    private static final String PREFS = "phone_mic_prefs";
    private static final String KEY_URL = "url";
    private static final String KEY_BOOST = "boost";
    private static final String KEY_AUTO_CONNECT = "auto_connect";
    private static final String KEY_NS = "ns";
    private static final String KEY_AGC = "agc";
    private static final String KEY_AEC = "aec";

    private static final int REQ_PERMS = 100;

    private TextView statusBadge;
    private ProgressBar vuBar;
    private Button toggleBtn;
    private TextView infoText;
    private TextView boostVal;
    private SeekBar boostSeek;
    private TextView settingsToggle;
    private LinearLayout settingsPanel;
    private EditText urlInput;
    private CheckBox autoConnectCheck;
    private CheckBox nsCheck;
    private CheckBox agcCheck;
    private CheckBox aecCheck;
    private CheckBox batteryCheck;

    private SharedPreferences prefs;
    private boolean settingsExpanded = false;
    private boolean updatingBatteryCheck = false;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_main);
        MicService.registerActivity(this);

        prefs = getSharedPreferences(PREFS, MODE_PRIVATE);

        statusBadge = findViewById(R.id.statusBadge);
        vuBar = findViewById(R.id.vuBar);
        toggleBtn = findViewById(R.id.toggleBtn);
        infoText = findViewById(R.id.infoText);
        boostVal = findViewById(R.id.boostVal);
        boostSeek = findViewById(R.id.boostSeek);
        settingsToggle = findViewById(R.id.settingsToggle);
        settingsPanel = findViewById(R.id.settingsPanel);
        urlInput = findViewById(R.id.urlInput);
        autoConnectCheck = findViewById(R.id.autoConnectCheck);
        nsCheck = findViewById(R.id.nsCheck);
        agcCheck = findViewById(R.id.agcCheck);
        aecCheck = findViewById(R.id.aecCheck);
        batteryCheck = findViewById(R.id.batteryCheck);

        String savedUrl = prefs.getString(KEY_URL, "").trim();
        urlInput.setText(savedUrl);

        float savedBoost = prefs.getFloat(KEY_BOOST, 1.0f);
        int progress = Math.max(0, Math.min(45, Math.round((savedBoost - 0.5f) * 10f)));
        boostSeek.setProgress(progress);
        boostVal.setText(String.format(Locale.US, "%.1fx", boostFromProgress(progress)));

        autoConnectCheck.setChecked(prefs.getBoolean(KEY_AUTO_CONNECT, true));
        nsCheck.setChecked(prefs.getBoolean(KEY_NS, true));
        agcCheck.setChecked(prefs.getBoolean(KEY_AGC, true));
        aecCheck.setChecked(prefs.getBoolean(KEY_AEC, false));

        // Expand settings automatically on first launch when no URL is saved yet.
        setSettingsExpanded(savedUrl.isEmpty());
        settingsToggle.setOnClickListener(v -> setSettingsExpanded(!settingsExpanded));

        boostSeek.setOnSeekBarChangeListener(new SeekBar.OnSeekBarChangeListener() {
            @Override
            public void onProgressChanged(SeekBar seekBar, int p, boolean fromUser) {
                float val = boostFromProgress(p);
                boostVal.setText(String.format(Locale.US, "%.1fx", val));
                prefs.edit().putFloat(KEY_BOOST, val).apply();
                if (MicService.isRunning()) {
                    Intent i = new Intent(MainActivity.this, MicService.class);
                    i.setAction(MicService.ACTION_SET_BOOST);
                    i.putExtra(MicService.EXTRA_BOOST, val);
                    startService(i);
                }
            }

            @Override
            public void onStartTrackingTouch(SeekBar seekBar) {
            }

            @Override
            public void onStopTrackingTouch(SeekBar seekBar) {
            }
        });

        autoConnectCheck.setOnCheckedChangeListener((b, c) -> prefs.edit().putBoolean(KEY_AUTO_CONNECT, c).apply());
        nsCheck.setOnCheckedChangeListener((b, c) -> prefs.edit().putBoolean(KEY_NS, c).apply());
        agcCheck.setOnCheckedChangeListener((b, c) -> prefs.edit().putBoolean(KEY_AGC, c).apply());
        aecCheck.setOnCheckedChangeListener((b, c) -> prefs.edit().putBoolean(KEY_AEC, c).apply());

        batteryCheck.setOnCheckedChangeListener((b, isChecked) -> {
            if (updatingBatteryCheck) {
                return;
            }
            openBatteryOptimizationSetting(isChecked);
        });

        toggleBtn.setOnClickListener(v -> {
            if (MicService.isRunning()) {
                stopMicService();
            } else {
                ensurePermissionsAndStart();
            }
        });

        updateBatteryCheckbox();

        // Auto-connect safely on fresh launch if enabled, URL is configured, and mic permission is granted.
        if (savedInstanceState == null
                && !MicService.isRunning()
                && autoConnectCheck.isChecked()
                && !savedUrl.isEmpty()
                && checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
            try {
                startMicService();
            } catch (Exception ex) {
                infoText.setText(ex.getMessage() != null ? ex.getMessage() : "Auto-connect failed");
            }
        }
    }

    @Override
    protected void onStart() {
        super.onStart();
        MicService.setStateListener(this);
        updateBatteryCheckbox();
    }

    @Override
    protected void onResume() {
        super.onResume();
        updateBatteryCheckbox();
    }

    @Override
    protected void onStop() {
        MicService.setStateListener(null);
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        MicService.unregisterActivity(this);
        super.onDestroy();
    }

    private void setSettingsExpanded(boolean expanded) {
        settingsExpanded = expanded;
        settingsPanel.setVisibility(expanded ? View.VISIBLE : View.GONE);
        settingsToggle.setText(expanded ? "Settings ▴" : "Settings ▾");
    }

    private static float boostFromProgress(int progress) {
        return 0.5f + (progress * 0.1f);
    }

    private void ensurePermissionsAndStart() {
        String url = urlInput.getText().toString().trim();
        if (url.isEmpty()) {
            setSettingsExpanded(true);
            infoText.setText("Enter server URL (e.g. http://192.168.1.x:8443)");
            return;
        }
        prefs.edit().putString(KEY_URL, url).apply();

        boolean needAudio = checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                != PackageManager.PERMISSION_GRANTED;
        boolean needNotif = Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED;

        if (needAudio || needNotif) {
            if (Build.VERSION.SDK_INT >= 33 && needAudio && needNotif) {
                requestPermissions(new String[]{
                        Manifest.permission.RECORD_AUDIO,
                        Manifest.permission.POST_NOTIFICATIONS
                }, REQ_PERMS);
            } else if (needAudio) {
                requestPermissions(new String[]{Manifest.permission.RECORD_AUDIO}, REQ_PERMS);
            } else {
                requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, REQ_PERMS);
            }
            return;
        }

        try {
            startMicService();
        } catch (Exception ex) {
            infoText.setText(ex.getMessage() != null ? ex.getMessage() : "Failed to start connection");
        }
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == REQ_PERMS) {
            if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
                try {
                    startMicService();
                } catch (Exception ex) {
                    infoText.setText(ex.getMessage() != null ? ex.getMessage() : "Failed to start connection");
                }
            } else {
                infoText.setText("Microphone permission is required");
            }
        }
    }

    private void startMicService() {
        String url = urlInput.getText().toString().trim();
        prefs.edit().putString(KEY_URL, url).apply();

        Intent i = new Intent(this, MicService.class);
        i.setAction(MicService.ACTION_START);
        i.putExtra(MicService.EXTRA_URL, url);
        i.putExtra(MicService.EXTRA_BOOST, boostFromProgress(boostSeek.getProgress()));
        i.putExtra(MicService.EXTRA_NS, nsCheck.isChecked());
        i.putExtra(MicService.EXTRA_AGC, agcCheck.isChecked());
        i.putExtra(MicService.EXTRA_AEC, aecCheck.isChecked());
        startForegroundService(i);
    }

    private void stopMicService() {
        Intent i = new Intent(this, MicService.class);
        i.setAction(MicService.ACTION_STOP);
        startService(i);
    }

    private void openBatteryOptimizationSetting(boolean wantIgnore) {
        try {
            if (wantIgnore) {
                Intent intent = new Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS);
                intent.setData(Uri.parse("package:" + getPackageName()));
                startActivity(intent);
            } else {
                startActivity(new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS));
            }
        } catch (Exception ex) {
            try {
                startActivity(new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS));
            } catch (Exception ignored) {
            }
        }
        // Revert visual state immediately until OS confirms the change in onResume().
        updateBatteryCheckbox();
    }

    private void updateBatteryCheckbox() {
        PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
        boolean ignoring = pm != null && pm.isIgnoringBatteryOptimizations(getPackageName());
        updatingBatteryCheck = true;
        batteryCheck.setChecked(ignoring);
        updatingBatteryCheck = false;
    }

    @Override
    public void onStateChanged(boolean running, String status, String stateKind, String info) {
        runOnUiThread(() -> {
            statusBadge.setText(status);
            int bg;
            int fg;
            switch (stateKind) {
                case "live":
                    bg = Color.parseColor("#3322C55E");
                    fg = Color.parseColor("#22C55E");
                    break;
                case "connecting":
                    bg = Color.parseColor("#33F59E0B");
                    fg = Color.parseColor("#F59E0B");
                    break;
                case "error":
                    bg = Color.parseColor("#33EF4444");
                    fg = Color.parseColor("#EF4444");
                    break;
                default:
                    bg = Color.parseColor("#334155");
                    fg = Color.parseColor("#94A3B8");
                    break;
            }
            statusBadge.setBackgroundTintList(ColorStateList.valueOf(bg));
            statusBadge.setTextColor(fg);

            if (running) {
                toggleBtn.setText("Disconnect");
                toggleBtn.setBackgroundTintList(ColorStateList.valueOf(Color.parseColor("#EF4444")));
                toggleBtn.setTextColor(Color.WHITE);
            } else {
                toggleBtn.setText("error".equals(stateKind) ? "Retry" : "Connect");
                toggleBtn.setBackgroundTintList(ColorStateList.valueOf(Color.parseColor("#22C55E")));
                toggleBtn.setTextColor(Color.parseColor("#052E16"));
                vuBar.setProgress(0);
            }

            infoText.setText(info != null ? info : "");
        });
    }

    @Override
    public void onLevelChanged(int levelPercent) {
        runOnUiThread(() -> vuBar.setProgress(levelPercent));
    }
}
