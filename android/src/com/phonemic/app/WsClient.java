package com.phonemic.app;

import android.util.Base64;

import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;
import java.security.cert.X509Certificate;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLEngine;
import javax.net.ssl.SSLParameters;
import javax.net.ssl.SSLSocket;
import javax.net.ssl.TrustManager;
import javax.net.ssl.X509ExtendedTrustManager;

/**
 * Minimal self-contained RFC 6455 WebSocket client supporting ws:// and wss://
 * (trusting self-signed LAN certificates).
 */
public final class WsClient {

    public interface Listener {
        void onText(String text);
        void onClose(int code, String reason);
    }

    private final Socket socket;
    private final DataInputStream in;
    private final OutputStream out;
    private final SecureRandom random = new SecureRandom();
    private volatile boolean closed = false;

    private WsClient(Socket socket, DataInputStream in, OutputStream out) {
        this.socket = socket;
        this.in = in;
        this.out = out;
    }

    /**
     * Normalizes a user-entered server URL into a ws:// or wss:// URL ending with /ws.
     */
    public static String normalizeWsUrl(String raw) {
        String s = raw == null ? "" : raw.trim();
        if (s.isEmpty()) {
            throw new IllegalArgumentException("Server URL is empty");
        }

        boolean hadScheme = s.contains("://");
        if (!hadScheme) {
            String lower = s.toLowerCase(Locale.US);
            if (lower.startsWith("localhost") || lower.startsWith("127.0.0.1")) {
                s = "http://" + s;
            } else {
                s = "https://" + s;
            }
        }

        URI uri = URI.create(s);
        String scheme = uri.getScheme() == null ? "https" : uri.getScheme().toLowerCase(Locale.US);
        String wsScheme;
        if (scheme.equals("https") || scheme.equals("wss")) {
            wsScheme = "wss";
        } else if (scheme.equals("http") || scheme.equals("ws")) {
            wsScheme = "ws";
        } else {
            throw new IllegalArgumentException("Unsupported scheme: " + scheme);
        }

        String host = uri.getHost();
        if (host == null || host.isEmpty()) {
            throw new IllegalArgumentException("Invalid host in URL");
        }

        int port = uri.getPort();
        if (port == -1 && !hadScheme) {
            port = 8443;
        } else if (port == -1) {
            port = wsScheme.equals("wss") ? 443 : 80;
        }

        String path = uri.getPath();
        if (path == null || path.isEmpty() || path.equals("/")) {
            path = "/ws";
        } else if (!path.endsWith("/ws")) {
            path = path.endsWith("/") ? (path + "ws") : (path + "/ws");
        }

        String hostPart = host.contains(":") ? ("[" + host + "]") : host;
        return wsScheme + "://" + hostPart + ":" + port + path;
    }

    public static WsClient connect(String rawUrl, int timeoutMs) throws Exception {
        String wsUrl = normalizeWsUrl(rawUrl);
        URI uri = URI.create(wsUrl);
        boolean secure = "wss".equalsIgnoreCase(uri.getScheme());
        String host = uri.getHost();
        int port = uri.getPort();
        if (port == -1) {
            port = secure ? 443 : 80;
        }
        String path = uri.getRawPath();
        if (path == null || path.isEmpty()) {
            path = "/ws";
        }
        if (uri.getRawQuery() != null && !uri.getRawQuery().isEmpty()) {
            path = path + "?" + uri.getRawQuery();
        }

        Socket rawSocket = new Socket();
        rawSocket.connect(new InetSocketAddress(host, port), timeoutMs);
        rawSocket.setTcpNoDelay(true);
        rawSocket.setSoTimeout(timeoutMs);

        Socket socket = rawSocket;
        if (secure) {
            SSLContext ctx = SSLContext.getInstance("TLS");
            ctx.init(null, new TrustManager[]{trustAllManager()}, new SecureRandom());
            // Omit IP literals as SNI host because rustls rejects IP addresses in SNI.
            String sniHost = isIpLiteral(host) ? null : host;
            SSLSocket ssl = (SSLSocket) ctx.getSocketFactory().createSocket(rawSocket, sniHost, port, true);
            ssl.setTcpNoDelay(true);
            ssl.setSoTimeout(timeoutMs);

            List<String> enabled = new ArrayList<>();
            for (String p : ssl.getSupportedProtocols()) {
                if ("TLSv1.3".equals(p) || "TLSv1.2".equals(p)) {
                    enabled.add(p);
                }
            }
            if (!enabled.isEmpty()) {
                ssl.setEnabledProtocols(enabled.toArray(new String[0]));
            }

            SSLParameters params = ssl.getSSLParameters();
            params.setEndpointIdentificationAlgorithm(null);
            ssl.setSSLParameters(params);

            try {
                ssl.startHandshake();
            } catch (Exception ex) {
                try {
                    ssl.close();
                } catch (IOException ignored) {
                }
                Throwable root = ex;
                while (root.getCause() != null && root.getCause() != root) {
                    root = root.getCause();
                }
                String detail = root.getMessage();
                if (detail == null || detail.isEmpty()) {
                    detail = ex.getMessage();
                }
                throw new IOException("TLS failed: " + root.getClass().getSimpleName()
                        + (detail != null ? (": " + detail) : ""), ex);
            }
            socket = ssl;
        }

        DataInputStream in = new DataInputStream(socket.getInputStream());
        OutputStream out = socket.getOutputStream();

        byte[] keyBytes = new byte[16];
        new SecureRandom().nextBytes(keyBytes);
        String wsKey = Base64.encodeToString(keyBytes, Base64.NO_WRAP);

        String hostHeader = (host.contains(":") ? ("[" + host + "]") : host) + ":" + port;
        String req = "GET " + path + " HTTP/1.1\r\n"
                + "Host: " + hostHeader + "\r\n"
                + "Upgrade: websocket\r\n"
                + "Connection: Upgrade\r\n"
                + "Sec-WebSocket-Key: " + wsKey + "\r\n"
                + "Sec-WebSocket-Version: 13\r\n\r\n";

        out.write(req.getBytes(StandardCharsets.US_ASCII));
        out.flush();

        String statusLine = readAsciiLine(in);
        if (statusLine == null || !statusLine.contains(" 101")) {
            socket.close();
            throw new IOException("WebSocket upgrade failed: " + statusLine);
        }

        // Consume remaining HTTP response headers.
        String line;
        while ((line = readAsciiLine(in)) != null && !line.isEmpty()) {
            // Skip header lines.
        }

        // Remove read timeout after handshake so idle sessions stay open.
        socket.setSoTimeout(0);
        return new WsClient(socket, in, out);
    }

    private static boolean isIpLiteral(String host) {
        if (host.contains(":")) {
            return true;
        }
        for (int i = 0; i < host.length(); i++) {
            char c = host.charAt(i);
            if ((c < '0' || c > '9') && c != '.') {
                return false;
            }
        }
        return !host.isEmpty();
    }

    private static X509ExtendedTrustManager trustAllManager() {
        return new X509ExtendedTrustManager() {
            @Override
            public void checkClientTrusted(X509Certificate[] chain, String authType) {
            }

            @Override
            public void checkServerTrusted(X509Certificate[] chain, String authType) {
            }

            @Override
            public void checkClientTrusted(X509Certificate[] chain, String authType, Socket socket) {
            }

            @Override
            public void checkServerTrusted(X509Certificate[] chain, String authType, Socket socket) {
            }

            @Override
            public void checkClientTrusted(X509Certificate[] chain, String authType, SSLEngine engine) {
            }

            @Override
            public void checkServerTrusted(X509Certificate[] chain, String authType, SSLEngine engine) {
            }

            @Override
            public X509Certificate[] getAcceptedIssuers() {
                return new X509Certificate[0];
            }
        };
    }

    private static String readAsciiLine(DataInputStream in) throws IOException {
        ByteArrayOutputStream buf = new ByteArrayOutputStream(128);
        int b;
        while ((b = in.read()) != -1) {
            if (b == '\n') {
                byte[] arr = buf.toByteArray();
                int len = arr.length;
                if (len > 0 && arr[len - 1] == '\r') {
                    len--;
                }
                return new String(arr, 0, len, StandardCharsets.US_ASCII);
            }
            buf.write(b);
        }
        return buf.size() == 0 ? null : buf.toString("US-ASCII");
    }

    public void readLoop(Listener listener) throws IOException {
        ByteArrayOutputStream fragBuf = new ByteArrayOutputStream();
        int fragOpcode = -1;

        while (!closed) {
            int b0 = in.read();
            if (b0 == -1) {
                listener.onClose(1006, "EOF");
                return;
            }
            int b1 = in.read();
            if (b1 == -1) {
                listener.onClose(1006, "EOF");
                return;
            }

            boolean fin = (b0 & 0x80) != 0;
            int opcode = b0 & 0x0F;
            boolean masked = (b1 & 0x80) != 0;
            long len = b1 & 0x7F;

            if (len == 126) {
                len = in.readUnsignedShort();
            } else if (len == 127) {
                len = in.readLong();
            }
            if (len < 0 || len > 16 * 1024 * 1024) {
                throw new IOException("Invalid frame length: " + len);
            }

            byte[] mask = null;
            if (masked) {
                mask = new byte[4];
                in.readFully(mask);
            }

            byte[] payload = new byte[(int) len];
            if (len > 0) {
                in.readFully(payload);
                if (masked) {
                    for (int i = 0; i < payload.length; i++) {
                        payload[i] ^= mask[i & 3];
                    }
                }
            }

            if (opcode == 0x8) {
                int code = 1000;
                String reason = "";
                if (payload.length >= 2) {
                    code = ((payload[0] & 0xFF) << 8) | (payload[1] & 0xFF);
                    if (payload.length > 2) {
                        reason = new String(payload, 2, payload.length - 2, StandardCharsets.UTF_8);
                    }
                }
                listener.onClose(code, reason);
                close();
                return;
            } else if (opcode == 0x9) {
                sendFrame(0xA, payload, 0, payload.length);
            } else if (opcode == 0xA) {
                // Ignore pong frames.
            } else if (opcode == 0x0) {
                if (fragOpcode != -1) {
                    fragBuf.write(payload);
                    if (fin) {
                        if (fragOpcode == 0x1) {
                            listener.onText(new String(fragBuf.toByteArray(), StandardCharsets.UTF_8));
                        }
                        fragBuf.reset();
                        fragOpcode = -1;
                    }
                }
            } else if (opcode == 0x1 || opcode == 0x2) {
                if (fin) {
                    if (opcode == 0x1) {
                        listener.onText(new String(payload, StandardCharsets.UTF_8));
                    }
                } else {
                    fragOpcode = opcode;
                    fragBuf.reset();
                    fragBuf.write(payload);
                }
            }
        }
    }

    public void sendText(String text) throws IOException {
        byte[] bytes = text.getBytes(StandardCharsets.UTF_8);
        sendFrame(0x1, bytes, 0, bytes.length);
    }

    public void sendBinary(byte[] data, int off, int len) throws IOException {
        sendFrame(0x2, data, off, len);
    }

    public void sendClose(int code, String reason) {
        try {
            byte[] reasonBytes = reason == null ? new byte[0] : reason.getBytes(StandardCharsets.UTF_8);
            byte[] payload = new byte[2 + reasonBytes.length];
            payload[0] = (byte) ((code >> 8) & 0xFF);
            payload[1] = (byte) (code & 0xFF);
            System.arraycopy(reasonBytes, 0, payload, 2, reasonBytes.length);
            sendFrame(0x8, payload, 0, payload.length);
        } catch (IOException ignored) {
        }
        close();
    }

    private synchronized void sendFrame(int opcode, byte[] data, int off, int len) throws IOException {
        if (closed) {
            throw new IOException("WebSocket closed");
        }
        int headerLen = 2 + (len <= 125 ? 0 : (len <= 65535 ? 2 : 8)) + 4;
        byte[] frame = new byte[headerLen + len];
        int p = 0;

        frame[p++] = (byte) (0x80 | (opcode & 0x0F));
        if (len <= 125) {
            frame[p++] = (byte) (0x80 | len);
        } else if (len <= 65535) {
            frame[p++] = (byte) (0x80 | 126);
            frame[p++] = (byte) ((len >> 8) & 0xFF);
            frame[p++] = (byte) (len & 0xFF);
        } else {
            frame[p++] = (byte) (0x80 | 127);
            long l = len;
            for (int i = 7; i >= 0; i--) {
                frame[p++] = (byte) ((l >> (8 * i)) & 0xFF);
            }
        }

        byte[] mask = new byte[4];
        random.nextBytes(mask);
        frame[p++] = mask[0];
        frame[p++] = mask[1];
        frame[p++] = mask[2];
        frame[p++] = mask[3];

        for (int i = 0; i < len; i++) {
            frame[p + i] = (byte) (data[off + i] ^ mask[i & 3]);
        }

        out.write(frame);
        out.flush();
    }

    public void close() {
        closed = true;
        try {
            socket.close();
        } catch (IOException ignored) {
        }
    }
}
