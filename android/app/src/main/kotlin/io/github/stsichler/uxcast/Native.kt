package io.github.stsichler.uxcast

import android.view.Surface

/** The Rust part, see `src/app.rs`. */
object Native {
    /** The arguments for [run], one per line. */
    const val ARGUMENTS = "UXCAST_ARGUMENTS"

    init {
        System.loadLibrary("uxcast")
    }

    /** Do what the arguments say; once per process. Returns the exit code. */
    @JvmStatic
    external fun run(): Int

    /** Wait up to a second for an encoder that needs the screen. */
    @JvmStatic
    external fun nextSurface(): Surface?
}
