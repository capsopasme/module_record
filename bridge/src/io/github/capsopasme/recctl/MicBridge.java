package io.github.capsopasme.recctl;

import android.os.Binder;
import android.os.Build;
import android.os.IBinder;
import android.os.Parcel;
import android.os.RemoteException;

import java.io.BufferedReader;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.InputStreamReader;
import java.io.PrintStream;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeSet;

/**
 * recctl's framework bridge for the microphone cut-off. Started by the recctl daemon with
 * app_process (as root) while the cut-off is on; see src/mic/bridge.rs for the line protocol.
 *
 * <p>Policy-free: it reports the audio mode, the HAL's real microphone mute state, the active
 * recordings and the uids holding a microphone-type foreground service ({@code st ...}) whenever
 * the framework says something changed, and executes {@code mute}/{@code lock}. The only state
 * it keeps is that foreground-service set, built from IProcessObserver callbacks (the framework
 * has no call to read it back). Every framework call goes through reflection on the
 * framework's own AIDL proxies (IAudioService, IAppOpsService), so nothing depends on transaction
 * codes. Callbacks are plain Binder objects handed to the framework through the interface's own
 * Stub.asInterface(): any call on them only means "state changed", the state is then read back
 * through the proxies — no parcel layout is parsed here.
 *
 * <p>Fail-open: the mute lock is an AppOps user restriction tied to {@link #LOCK_TOKEN}, which the
 * system drops when this process dies; when stdin closes (the daemon is gone) or stdout breaks,
 * the bridge lifts the lock, unmutes and exits.
 */
public final class MicBridge {
    private static final String CALLER = "com.android.shell";
    private static final int USER_ALL = -1;
    private static final int USER_SYSTEM = 0;

    private static final Binder LOCK_TOKEN = new Binder();
    private static final Object OUT_LOCK = new Object();
    /** Held while a state line is taken and printed, and while a mute is applied and acked: a
     *  state line printed after "muted …" was then taken after the mute. */
    private static final Object STATE_LOCK = new Object();
    private static final Object DIRTY_LOCK = new Object();
    /** Guards {@link #micFgs}. */
    private static final Object FGS_LOCK = new Object();
    /** pid → uid of the processes holding a microphone-type foreground service. */
    private static final Map<Integer, Integer> micFgs = new HashMap<>();

    private static PrintStream out;
    private static Object audio;
    private static Object appOps;
    private static int opMuteMicrophone = 44;
    private static int fgsTypeMicrophone = 128;
    private static volatile boolean locked;
    private static boolean dirty;
    private static boolean released;
    // the framework holds these through binder references; kept here so nothing depends on that
    private static Ping recordingsCb;
    private static Ping modeCb;
    private static ProcessWatch processCb;
    private static IBinder.DeathRecipient deathCb;

    private MicBridge() {}

    public static void main(String[] args) {
        out = new PrintStream(new FileOutputStream(FileDescriptor.out), false);
        String cmd = args.length > 0 ? args[0] : "serve";
        try {
            switch (cmd) {
                case "unmute":
                    System.exit(unmuteOnce());
                    break;
                case "probe":
                    System.exit(probe());
                    break;
                default:
                    serve();
            }
        } catch (Throwable t) {
            emit("err fatal " + describe(t));
            if (audio != null) release();
            System.exit(2);
        }
    }

    // ---- modes ----------------------------------------------------------------------------------

    private static void serve() throws Exception {
        // at boot the daemon may be up before system_server has published its services
        IBinder a = waitService("audio", 90_000);
        IBinder o = waitService("appops", 90_000);
        if (a == null || o == null) {
            emit("err system services not available");
            System.exit(3);
        }
        audio = asInterface("android.media.IAudioService", a);
        appOps = asInterface("com.android.internal.app.IAppOpsService", o);
        opMuteMicrophone = staticInt("android.app.AppOpsManager", "OP_MUTE_MICROPHONE", 44);

        Thread emitter = new Thread(MicBridge::emitLoop, "emit");
        emitter.setDaemon(true);
        emitter.start();

        recordingsCb = new Ping("android.media.IRecordingConfigDispatcher");
        call(audio, "registerRecordingCallback",
                new Args().obj(asInterface("android.media.IRecordingConfigDispatcher", recordingsCb)));
        int haveModeCb = 0;
        try {
            modeCb = new Ping("android.media.IAudioModeDispatcher");
            call(audio, "registerModeDispatcher",
                    new Args().obj(asInterface("android.media.IAudioModeDispatcher", modeCb)));
            haveModeCb = 1;
        } catch (Throwable t) {
            emit("log no mode callback, recordings only: " + describe(t));
        }
        // VoIP apps start a microphone foreground service for a call (WeChat: when it dials, long
        // before it opens its recorder); seen through the process observer
        int haveFgsCb = 0;
        try {
            IBinder am = waitService("activity", 10_000);
            if (am == null) throw new IllegalStateException("no activity service");
            fgsTypeMicrophone = staticInt("android.content.pm.ServiceInfo",
                    "FOREGROUND_SERVICE_TYPE_MICROPHONE", 128);
            processCb = new ProcessWatch();
            call(asInterface("android.app.IActivityManager", am), "registerProcessObserver",
                    new Args().obj(asInterface(ProcessWatch.DESC, processCb)));
            haveFgsCb = 1;
        } catch (Throwable t) {
            emit("log no process observer, VoIP calls are seen by their recording only: " + describe(t));
        }
        // system_server restarted: every registration is gone, let the daemon start a new bridge
        deathCb = new IBinder.DeathRecipient() {
            @Override
            public void binderDied() {
                emit("log audio service died");
                System.exit(4);
            }
        };
        a.linkToDeath(deathCb, 0);

        emit("ready sdk=" + Build.VERSION.SDK_INT + " mode_cb=" + haveModeCb + " fgs_cb=" + haveFgsCb
                + " op=" + opMuteMicrophone);
        markDirty();

        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        String line;
        while ((line = in.readLine()) != null) {
            line = line.trim();
            if (line.equals("quit")) break;
            handle(line);
        }
        release();
        System.exit(0);
    }

    /** One-shot, after the bridge failed for good: make sure the microphone is not left muted. */
    private static int unmuteOnce() throws Exception {
        IBinder a = waitService("audio", 10_000);
        if (a == null) {
            emit("err no audio service");
            return 3;
        }
        audio = asInterface("android.media.IAudioService", a);
        setMute(false);
        emit("ok muted=" + (halMuted() ? 1 : 0));
        return 0;
    }

    /** Diagnostics: one state line and the framework's own view of the mute. */
    private static int probe() throws Exception {
        IBinder a = waitService("audio", 10_000);
        if (a == null) {
            emit("err no audio service");
            return 3;
        }
        audio = asInterface("android.media.IAudioService", a);
        emit("sdk " + Build.VERSION.SDK_INT + " " + Build.MANUFACTURER + " " + Build.MODEL);
        emit("framework_muted " + bool(call(audio, "isMicrophoneMuted", new Args())));
        emit(stateLine());
        return 0;
    }

    // ---- commands -------------------------------------------------------------------------------

    private static void handle(String line) {
        try {
            switch (line) {
                case "mute 1":
                case "mute 0": {
                    boolean on = line.endsWith("1");
                    synchronized (STATE_LOCK) {
                        try {
                            setMute(on);
                        } catch (Throwable t) {
                            emit("muted " + (on ? 1 : 0) + " err " + describe(t));
                            markDirty();
                            break;
                        }
                        emit("muted " + (on ? 1 : 0) + " " + (halMuted() ? 1 : 0));
                    }
                    markDirty();
                    break;
                }
                case "lock 1":
                case "lock 0":
                    boolean on = line.endsWith("1");
                    setLock(on);
                    emit("locked " + (on ? 1 : 0));
                    break;
                case "sync":
                    markDirty();
                    break;
                case "":
                    break;
                default:
                    emit("err unknown command " + line);
            }
        } catch (Throwable t) {
            if (line.startsWith("lock")) emit("locked err " + describe(t));
            else emit("err " + line + ": " + describe(t));
            markDirty();
        }
    }

    private static void setMute(boolean on) throws Exception {
        // AudioService.setMicrophoneMute(on, callingPackage, userId, attributionTag); the user id
        // is USER_SYSTEM so the HAL is always reached, whoever the current user is
        call(audio, "setMicrophoneMute", new Args().bool(on).str(CALLER).i(USER_SYSTEM).str(null));
    }

    private static void setLock(boolean on) throws Exception {
        // IAppOpsService.setUserRestriction(code, restricted, token, userHandle, excluded)
        call(appOps, "setUserRestriction",
                new Args().i(opMuteMicrophone).bool(on).binder(LOCK_TOKEN).i(USER_ALL));
        locked = on;
    }

    private static synchronized void release() {
        if (released) return;
        released = true;
        try {
            if (locked && appOps != null) setLock(false);
        } catch (Throwable t) {
            emit("err unlock: " + describe(t));
        }
        try {
            setMute(false);
        } catch (Throwable t) {
            emit("err unmute: " + describe(t));
        }
    }

    // ---- state ----------------------------------------------------------------------------------

    private static void markDirty() {
        synchronized (DIRTY_LOCK) {
            dirty = true;
            DIRTY_LOCK.notifyAll();
        }
    }

    /** Coalesces bursts of callbacks into one state line. */
    private static void emitLoop() {
        while (true) {
            synchronized (DIRTY_LOCK) {
                while (!dirty) {
                    try {
                        DIRTY_LOCK.wait();
                    } catch (InterruptedException e) {
                        return;
                    }
                }
                dirty = false;
            }
            try {
                synchronized (STATE_LOCK) {
                    emit(stateLine());
                }
            } catch (Throwable t) {
                emit("err state: " + describe(t));
            }
        }
    }

    private static String stateLine() throws Exception {
        int mode = num(call(audio, "getMode", new Args()), -1);
        boolean muted = halMuted();
        Object list = call(audio, "getActiveRecordingConfigurations", new Args());
        StringBuilder sb = new StringBuilder(128).append("st ").append(mode).append(' ').append(muted ? 1 : 0);
        if (list instanceof List) {
            for (Object c : (List<?>) list) {
                sb.append(' ').append(num(get(c, "getClientUid"), -1))
                        .append(',').append(num(get(c, "getClientAudioSource"), -1))
                        .append(',').append(bool(get(c, "isClientSilenced")) ? 1 : 0)
                        .append(',').append(deviceType(c))
                        .append(',').append(num(get(c, "getClientAudioSessionId"), 0))
                        .append(',').append(token(get(c, "getClientPackageName")));
            }
        }
        synchronized (FGS_LOCK) {
            for (int uid : new TreeSet<>(micFgs.values())) sb.append(" m:").append(uid);
        }
        return sb.toString();
    }

    /** AudioFlinger's (= the HAL's) mute state, not AudioService's cached copy. */
    private static boolean halMuted() {
        try {
            Method m = Class.forName("android.media.AudioSystem").getMethod("isMicrophoneMuted");
            return bool(m.invoke(null));
        } catch (Throwable t) {
            try {
                return bool(call(audio, "isMicrophoneMuted", new Args()));
            } catch (Throwable t2) {
                return false;
            }
        }
    }

    private static int deviceType(Object config) {
        try {
            Object dev = get(config, "getAudioDevice");
            return dev == null ? 0 : num(get(dev, "getType"), 0);
        } catch (Throwable t) {
            return 0;
        }
    }

    // ---- output ---------------------------------------------------------------------------------

    private static void emit(String line) {
        boolean broken;
        synchronized (OUT_LOCK) {
            out.print(line);
            out.print('\n');
            out.flush();
            broken = out.checkError();
        }
        if (broken) {
            // the daemon is gone (its end of the pipe closed; SIGPIPE is ignored)
            if (audio != null) release();
            System.exit(0);
        }
    }

    private static String describe(Throwable t) {
        Throwable c = t;
        while ((c instanceof InvocationTargetException) && c.getCause() != null) c = c.getCause();
        String m = c.getClass().getSimpleName() + (c.getMessage() == null ? "" : ": " + c.getMessage());
        return m.replace('\n', ' ').replace('\r', ' ');
    }

    /** A package name as a protocol token: [A-Za-z0-9._] only, "-" when unknown. */
    private static String token(Object s) {
        if (!(s instanceof String) || ((String) s).isEmpty()) return "-";
        StringBuilder b = new StringBuilder(((String) s).length());
        for (char ch : ((String) s).toCharArray()) {
            boolean ok = (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9')
                    || ch == '.' || ch == '_';
            b.append(ok ? ch : '_');
        }
        return b.toString();
    }

    // ---- reflection -----------------------------------------------------------------------------

    private static IBinder waitService(String name, long timeoutMs) throws Exception {
        Method check = Class.forName("android.os.ServiceManager").getMethod("checkService", String.class);
        long end = System.nanoTime() + timeoutMs * 1_000_000L;
        while (true) {
            IBinder b = (IBinder) check.invoke(null, name);
            if (b != null) return b;
            if (System.nanoTime() > end) return null;
            Thread.sleep(500);
        }
    }

    private static Object asInterface(String iface, IBinder b) throws Exception {
        return Class.forName(iface + "$Stub").getMethod("asInterface", IBinder.class).invoke(null, b);
    }

    private static int staticInt(String cls, String field, int fallback) {
        try {
            Field f = Class.forName(cls).getField(field);
            return f.getInt(null);
        } catch (Throwable t) {
            return fallback;
        }
    }

    private static Object get(Object target, String name) throws Exception {
        return call(target, name, new Args());
    }

    /**
     * Calls the public method {@code name} with the most parameters, filling them by type from
     * {@code a} in order (booleans, ints, Strings, IBinders, other objects; missing ones become
     * false / 0 / null). Survives the framework adding parameters between releases.
     */
    private static Object call(Object target, String name, Args a) throws Exception {
        Method best = null;
        for (Method m : target.getClass().getMethods()) {
            if (!m.getName().equals(name)) continue;
            if (best == null || m.getParameterTypes().length > best.getParameterTypes().length) best = m;
        }
        if (best == null) throw new NoSuchMethodException(target.getClass().getName() + "." + name);
        Class<?>[] p = best.getParameterTypes();
        Object[] v = new Object[p.length];
        int bi = 0, ii = 0, si = 0, ni = 0, oi = 0;
        for (int k = 0; k < p.length; k++) {
            Class<?> t = p[k];
            if (t == boolean.class) v[k] = bi < a.bools.size() ? a.bools.get(bi++) : Boolean.FALSE;
            else if (t == int.class) v[k] = ii < a.ints.size() ? a.ints.get(ii++) : 0;
            else if (t == long.class) v[k] = 0L;
            else if (t == String.class) v[k] = si < a.strs.size() ? a.strs.get(si++) : null;
            else if (t == IBinder.class) v[k] = ni < a.binders.size() ? a.binders.get(ni++) : null;
            else if (t.isPrimitive()) throw new NoSuchMethodException(name + ": unexpected " + t);
            else v[k] = oi < a.objs.size() ? a.objs.get(oi++) : null;
        }
        try {
            return best.invoke(target, v);
        } catch (InvocationTargetException e) {
            Throwable c = e.getCause();
            if (c instanceof Exception) throw (Exception) c;
            throw e;
        }
    }

    private static int num(Object o, int fallback) {
        return o instanceof Number ? ((Number) o).intValue() : fallback;
    }

    private static boolean bool(Object o) {
        return o instanceof Boolean && (Boolean) o;
    }

    private static final class Args {
        final List<Boolean> bools = new ArrayList<>();
        final List<Integer> ints = new ArrayList<>();
        final List<String> strs = new ArrayList<>();
        final List<IBinder> binders = new ArrayList<>();
        final List<Object> objs = new ArrayList<>();

        Args bool(boolean v) {
            bools.add(v);
            return this;
        }

        Args i(int v) {
            ints.add(v);
            return this;
        }

        Args str(String v) {
            strs.add(v);
            return this;
        }

        Args binder(IBinder v) {
            binders.add(v);
            return this;
        }

        Args obj(Object v) {
            objs.add(v);
            return this;
        }
    }

    /**
     * IProcessObserver: keeps {@link #micFgs} from onForegroundServicesChanged(pid, uid, types) and
     * onProcessDied(pid, uid); every other method is ignored. Only the leading int arguments are
     * read, after the interface token; the transaction codes come from the framework's own Stub,
     * so a reordered interface is still read right (and an unknown one is not read at all).
     */
    private static final class ProcessWatch extends Binder {
        static final String DESC = "android.app.IProcessObserver";
        private final int codeFgs = txCode("onForegroundServicesChanged");
        private final int codeDied = txCode("onProcessDied");

        ProcessWatch() {
            if (codeFgs < FIRST_CALL_TRANSACTION) {
                throw new IllegalStateException("IProcessObserver.onForegroundServicesChanged not found");
            }
            attachInterface(null, DESC);
        }

        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
            if (code < FIRST_CALL_TRANSACTION || code > LAST_CALL_TRANSACTION) {
                return super.onTransact(code, data, reply, flags);
            }
            if (code != codeFgs && code != codeDied) return true;
            try {
                data.enforceInterface(DESC);
                int pid = data.readInt();
                int uid = data.readInt();
                boolean mic = code == codeFgs && (data.readInt() & fgsTypeMicrophone) != 0;
                boolean changed;
                synchronized (FGS_LOCK) {
                    Integer old = mic ? micFgs.put(pid, uid) : micFgs.remove(pid);
                    changed = mic ? !Integer.valueOf(uid).equals(old) : old != null;
                }
                if (changed) markDirty();
            } catch (RuntimeException e) {
                // a parcel this build cannot read: the recording rule still covers the call
            }
            return true;
        }

        private static int txCode(String method) {
            try {
                Field f = Class.forName(DESC + "$Stub").getDeclaredField("TRANSACTION_" + method);
                f.setAccessible(true);
                return f.getInt(null);
            } catch (ReflectiveOperationException | RuntimeException e) {
                return -1;
            }
        }
    }

    /**
     * A callback for a oneway framework interface: any call means "something changed".
     * attachInterface(null, …) gives it the interface descriptor while asInterface() still wraps
     * it in the framework's Proxy, which is what the registration methods expect.
     */
    private static final class Ping extends Binder {
        Ping(String descriptor) {
            attachInterface(null, descriptor);
        }

        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
            if (code >= FIRST_CALL_TRANSACTION && code <= LAST_CALL_TRANSACTION) {
                markDirty();
                return true;
            }
            return super.onTransact(code, data, reply, flags);
        }
    }
}
