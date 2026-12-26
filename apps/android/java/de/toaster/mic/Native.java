package de.toaster.mic;

import android.content.Context;

/** JNI surface of libtoaster_engine.so (Rust). Loaded only in the :audio process. */
final class Native {
    static { System.loadLibrary("toaster_engine"); }
    private Native() { }
    /** paused: the user just stopped the microphone, the PC must not restart it for the current use. */
    static native int start(Context context, boolean standby, boolean paused);
    static native void stop();
    static native void setMuted(boolean muted);
    static native void setGain(int percent);
    static native void setLeft(int left);
    static native void setLive(boolean live);
    /** Always-On: stop the running capture until the PC no longer needs it. */
    static native void pause();
    /** A decision of the user about one paired PC: pc_allow, pc_deny, pc_block, pc_unblock, pc_remove. */
    static native void pc(String command, int id);
    static native void networkChanged();
    static native boolean isRunning();
    /** Called by the engine from its control thread. */
    static void onEngineEvent(int event, int profile) { MicService.post(event, profile); }
}
