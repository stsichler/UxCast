package io.github.stsichler.uxcast

import android.annotation.SuppressLint
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.AudioTimestamp
import android.media.AudioTrack
import android.media.projection.MediaProjection
import android.os.Process
import android.util.Log
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.math.abs

/**
 * Measures how much later sound can be captured than it is heard. Android does not tell it, and it
 * depends on the device and on what plays the sound: apps show their pictures to match that.
 *
 * Plays marks that are too quiet to hear, captures only them, and compares the times.
 */
class SoundDelay(private val projection: MediaProjection) {
    /** In nanoseconds; less than 0 if sound is captured before it is heard. */
    @Volatile
    var nanos = 0L
        private set

    private val measured = CountDownLatch(1)

    /** Waits for the first result, but not for long. */
    fun first(): Long {
        if (!measured.await(LIMIT_SECONDS, TimeUnit.SECONDS)) Log.w(TAG, "cannot measure the delay of the sound")
        return nanos
    }

    /** Runs until the capture fails; the thread ends with the process. */
    fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
        var track: AudioTrack? = null
        var record: AudioRecord? = null
        try {
            track = openTrack()
            record = openRecord()
            record.startRecording()
            track.play()
            compare(track, record)
        } catch (e: RuntimeException) {
            Log.w(TAG, "cannot measure the delay of the sound", e)
        } finally {
            track?.release()
            record?.release()
        }
    }

    private fun openTrack(): AudioTrack = AudioTrack.Builder()
        .setAudioAttributes(AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).build())
        .setAudioFormat(format(AudioFormat.CHANNEL_OUT_STEREO))
        .build()

    @SuppressLint("MissingPermission") // the service starts this only with it
    private fun openRecord(): AudioRecord = AudioRecord.Builder()
        .setAudioFormat(format(AudioFormat.CHANNEL_IN_STEREO))
        .setBufferSizeInBytes(BUFFER_PIECES * PIECE * CHANNELS * Short.SIZE_BYTES)
        .setAudioPlaybackCaptureConfig(
            AudioPlaybackCaptureConfiguration.Builder(projection).addMatchingUid(Process.myUid()).build()
        )
        .build()

    private fun format(channels: Int) = AudioFormat.Builder()
        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
        .setSampleRate(RATE)
        .setChannelMask(channels)
        .build()

    private fun compare(track: AudioTrack, record: AudioRecord) {
        val silence = ShortArray(PIECE * CHANNELS)
        // A tone of 1 kHz
        val mark = ShortArray(PIECE * CHANNELS) { if (it / CHANNELS / 22 % 2 == 0) LOUDNESS else (-LOUDNESS).toShort() }
        val captured = ShortArray(PIECE * CHANNELS)
        val results = LongArray(RESULTS)
        var count = 0
        var piece = 0L
        var read = 0L
        var quiet = 0
        val timestamp = AudioTimestamp()
        while (true) {
            val samples = if (piece % PERIOD == 0L) mark else silence
            if (track.write(samples, 0, samples.size) != samples.size) return
            piece++
            if (record.read(captured, 0, captured.size) != captured.size) return
            val start = captured.indexOfFirst { abs(it.toInt()) > LOUDNESS / 4 }
            val position = read + start / CHANNELS
            read += PIECE
            if (start < 0) {
                quiet++
                continue
            }
            val new = quiet > PERIOD / 4
            quiet = 0
            if (!new || record.getTimestamp(timestamp, AudioTimestamp.TIMEBASE_MONOTONIC) != AudioRecord.SUCCESS) continue
            val capturedAt = timestamp.nanoTime + (position - timestamp.framePosition) * SECOND / RATE
            if (!track.getTimestamp(timestamp)) continue
            // Which sample is heard at that time; the mark is the one closest to it
            val heard = timestamp.framePosition + (capturedAt - timestamp.nanoTime) * RATE / SECOND
            val period = PERIOD * PIECE
            val since = Math.floorMod(heard, period)
            val delay = (if (since > period / 2) since - period else since) * SECOND / RATE
            results[count++ % RESULTS] = delay
            if (count >= FIRST_RESULTS) {
                val known = results.take(count).sorted()
                nanos = known[known.size / 2]
                if (measured.count > 0) Log.i(TAG, "sound can be captured ${nanos / 1_000_000} ms after it is heard")
                measured.countDown()
            }
        }
    }

    private companion object {
        const val TAG = "UxCast"
        const val SECOND = 1_000_000_000L
        const val RATE = 44100
        const val CHANNELS = 2

        /** Samples (per channel) in 10 ms. */
        const val PIECE = RATE / 100

        /** Pieces from mark to mark: 0.5 s. */
        const val PERIOD = 50L

        /** 200 ms. */
        const val BUFFER_PIECES = 20

        /** Of 32767: about -66 dB. */
        const val LOUDNESS: Short = 16

        /** The median of so many counts, at the beginning of fewer. */
        const val RESULTS = 9
        const val FIRST_RESULTS = 3
        const val LIMIT_SECONDS = 4L
    }
}
