package io.github.stsichler.uxcast

import android.view.Surface

/** The Rust part, see `src/app.rs`. */
object Native {
    /** The arguments for [run], one per line. */
    const val ARGUMENTS = "UXCAST_ARGUMENTS"

    /** The receivers found, see [Receivers.toJson]. */
    const val SERVICES = "UXCAST_SERVICES"

    /** Number of the pipe from [Sound]. */
    const val SOUND = "UXCAST_SOUND"

    init {
        System.loadLibrary("uxcast")
    }

    /** Do what the arguments say; once per process. Returns the exit code. */
    @JvmStatic
    external fun run(): Int

    /** Wait up to a second for a capture that needs the screen. */
    @JvmStatic
    external fun nextSurface(): Surface?

    /** Size of the last [nextSurface]: width in the upper 16 bits, height in the lower ones. */
    @JvmStatic
    external fun surfaceSize(): Int

    /** The size of what is captured, as the device is held now. */
    @JvmStatic
    external fun setScreenSize(width: Int, height: Int)

    /** Whether to send black instead of the screen. */
    @JvmStatic
    external fun setHidden(hidden: Boolean)

    /** Wait up to a second until sound is wanted. Returns whether it is. */
    @JvmStatic
    external fun soundWanted(): Boolean
}
