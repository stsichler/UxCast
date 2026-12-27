package io.github.stsichler.uxcast

import android.annotation.SuppressLint
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.AudioTimestamp
import android.media.projection.MediaProjection
import android.os.ParcelFileDescriptor
import android.os.Process
import android.util.Log
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Captures what apps play and writes it into a pipe: pieces of 10 ms, each after the time when its
 * first sample was heard (8 bytes, nanoseconds). See `src/media/android/sound.rs`.
 */
class Sound(private val projection: MediaProjection, private val delay: SoundDelay) {
    /** Runs until the other end of the pipe is closed or the capture fails. */
    fun run(pipe: ParcelFileDescriptor) {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        while (!Native.soundWanted()) {
            // Until it is; the thread ends with the process
        }
        ParcelFileDescriptor.AutoCloseOutputStream(pipe).use { output ->
            var record: AudioRecord? = null
            try {
                record = open()
                record.startRecording()
                copy(record, output.channel)
            } catch (e: IOException) {
                Log.i(TAG, "sound ends: $e")
            } catch (e: RuntimeException) {
                Log.w(TAG, "cannot capture sound", e)
            } finally {
                record?.release()
            }
        }
    }

    @SuppressLint("MissingPermission") // the service starts this only with it
    private fun open(): AudioRecord {
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(RATE)
            .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
            .build()
        val capture = AudioPlaybackCaptureConfiguration.Builder(projection)
            .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
            .addMatchingUsage(AudioAttributes.USAGE_GAME)
            .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
            .build()
        return AudioRecord.Builder()
            .setAudioFormat(format)
            .setBufferSizeInBytes(BUFFER_PIECES * PIECE * FRAME_BYTES)
            .setAudioPlaybackCaptureConfig(capture)
            .build()
    }

    private fun copy(record: AudioRecord, output: java.nio.channels.FileChannel) {
        val buffer = ByteBuffer.allocateDirect(TIME_BYTES + PIECE * FRAME_BYTES)
            .order(ByteOrder.LITTLE_ENDIAN)
        buffer.position(TIME_BYTES)
        val samples = buffer.slice()
        val timestamp = AudioTimestamp()
        var position = 0L
        var time = 0L
        while (true) {
            val size = record.read(samples, samples.capacity(), AudioRecord.READ_BLOCKING)
            if (size != samples.capacity()) throw IOException("AudioRecord returned $size")
            val known = record.getTimestamp(timestamp, AudioTimestamp.TIMEBASE_MONOTONIC)
            val read = if (known == AudioRecord.SUCCESS) {
                timestamp.nanoTime + (position - timestamp.framePosition) * SECOND / RATE
            } else {
                System.nanoTime() - PIECE * SECOND / RATE
            }
            val measured = read - delay.nanos
            // Follow the clock slowly: pieces are delivered in bursts
            val difference = measured - time
            time += if (difference in -JUMP..JUMP) difference / 32 else difference
            buffer.putLong(0, time)
            buffer.clear()
            while (buffer.hasRemaining()) output.write(buffer)
            position += PIECE
            time += PIECE * SECOND / RATE
        }
    }

    private companion object {
        const val TAG = "UxCast"
        const val SECOND = 1_000_000_000L
        const val RATE = 44100
        const val FRAME_BYTES = 4
        const val TIME_BYTES = 8

        /** Samples (per channel) in 10 ms. */
        const val PIECE = RATE / 100

        /** 200 ms. */
        const val BUFFER_PIECES = 20

        /** A larger difference is a gap in the sound. */
        const val JUMP = SECOND / 10
    }
}
