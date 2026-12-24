package com.example.velora

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import java.io.InputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketTimeoutException
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.max

private const val AUDIO_PORT = 47991
private const val RATE = 48000
private const val FRAME = 960
private const val PCM_BYTES = 3840
private const val MAX_AUDIO_PACKET = 4096

/** Receives audio separately so a slow player never blocks video or controller processing. */
internal class StreamAudioReceiver(
    private val host: InetAddress,
    private val local: InetAddress,
    private val port: Int=47991,
    private val bufferMs: Int=60,
    private val volume: Int=100,
    private val authorized: () -> Boolean,
    private val notify: (String) -> Unit
) {
    private val active = AtomicBoolean(true)
    @Volatile private var server: ServerSocket? = null
    @Volatile private var peer: Socket? = null

    fun start() {
        Thread({ run() }, "Velora-audio").start()
    }

    fun stop() {
        active.set(false)
        try { peer?.close() } catch (_: Exception) {}
        try { server?.close() } catch (_: Exception) {}
    }

    // Preserve partially received records across TCP timeouts.
    private fun exact(input: InputStream, dst: ByteArray, length: Int, idle: () -> Unit): Boolean {
        var position = 0
        while (position < length && active.get()) {
            try {
                val n = input.read(dst, position, length-position)
                if (n < 0) return false
                position += n
            } catch (_: SocketTimeoutException) {
                idle()
            }
        }
        return position == length
    }

    private fun run() {
        var output: AudioPlayback? = null
        try {
            if (!active.get()) return
            val listening = ServerSocket()
            server = listening
            listening.reuseAddress = true
            listening.soTimeout = 250
            listening.bind(InetSocketAddress(local,port))
            notify("Audio: listening")
            while (active.get() && peer == null) {
                try {
                    val accepted = listening.accept()
                    if (accepted.inetAddress == host && authorized()) peer = accepted else accepted.close()
                } catch (_: SocketTimeoutException) {}
            }
            val connected = peer ?: return
            if (!active.get()) return
            connected.soTimeout = 30
            connected.tcpNoDelay = true
            val input = connected.getInputStream().buffered(8192)
            val hello = ByteArray(12)
            if (!exact(input,hello,hello.size) {}) return
            val h = ByteBuffer.wrap(hello).order(ByteOrder.BIG_ENDIAN)
            require(h.int == 0x52534131) { "Bad RSA1 audio handshake" }
            val mode = h.get().toInt() and 255
            require(mode == 1 || mode == 2) { "Unsupported audio codec" }
            require(h.get().toInt() == 2 &&
                (h.short.toInt() and 65535) == FRAME && h.int == RATE) {
                "Expected stereo 48 kHz, 20 ms frames"
            }
            val name = if (mode == 1) "Opus" else "PCM"
            val player = AudioPlayback(mode, active, bufferMs, volume)
            output = player
            player.open()
            notify("Audio: $name connected — play something on Windows")

            val header = ByteArray(6)
            val payload = ByteArray(MAX_AUDIO_PACKET)
            var count = 0L
            var lastReport = System.nanoTime()

            fun report() {
                val now = System.nanoTime()
                if (now-lastReport >= 1_000_000_000L) {
                    notify("Audio: $name | packets $count | PCM bytes ${player.written} | drops ${player.dropped}")
                    lastReport = now
                }
            }
            fun idle() { player.drain(); report() }

            while (active.get()) {
                if (!exact(input,header,header.size,::idle)) break
                val record = ByteBuffer.wrap(header).order(ByteOrder.BIG_ENDIAN)
                val sequence = record.int.toLong() and 0xffffffffL
                val length = record.short.toInt() and 65535
                require(length in 1..MAX_AUDIO_PACKET && (mode != 2 || length == PCM_BYTES)) {
                    "Invalid audio packet length $length"
                }
                if (!exact(input,payload,length,::idle)) break
                count++
                player.offer(payload,length,sequence)
                report()
            }
            if (active.get()) notify("Audio: stream ended")
        } catch (e: Exception) {
            if (active.get()) {
                Log.w("VeloraAudio", "Audio session failed", e)
                notify("Audio error: ${e.message ?: e.javaClass.simpleName}")
            }
        } finally {
            output?.close()
            try { peer?.close() } catch (_: Exception) {}
            try { server?.close() } catch (_: Exception) {}
            peer = null
            server = null
        }
    }
}

private class AudioPlayback(
    private val mode: Int,
    private val active: AtomicBoolean,
    private val bufferMs: Int,
    private val volume: Int
) {
    private var track: AudioTrack? = null
    private var decoder: MediaCodec? = null
    private val info = MediaCodec.BufferInfo()
    private var playing = false
    var written = 0L
        private set
    var dropped = 0L
        private set

    fun open() {
        val min = AudioTrack.getMinBufferSize(RATE, AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT)
        require(min > 0) { "Stereo audio output unavailable: $min" }
        // Keep the track near 60 ms or the device's required minimum.
        val capacity = ((max(min, RATE * 4 * bufferMs.coerceIn(20,200) / 1000)+3)/4)*4
        val sink = AudioTrack.Builder()
            .setAudioAttributes(AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_GAME)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .build())
            .setAudioFormat(AudioFormat.Builder()
                .setSampleRate(RATE)
                .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .build())
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setBufferSizeInBytes(capacity)
            .build()
        track = sink
        sink.setVolume(volume.coerceIn(0,100)/100f)
        require(sink.state == AudioTrack.STATE_INITIALIZED) { "AudioTrack could not initialize" }

        if (mode == 1) {
            // Live-only Opus. Zero pre-skip leaves the short encoder priming delay
            // intact; precise A/V timestamp alignment is a future protocol step.
            val opusHead = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN).apply {
                put("OpusHead".toByteArray(Charsets.US_ASCII))
                put(1.toByte())
                put(2.toByte())
                putShort(0.toShort())
                putInt(RATE)
                putShort(0.toShort())
                put(0.toByte())
                flip()
            }
            fun nanos(n: Long) = ByteBuffer.allocate(8).order(ByteOrder.nativeOrder()).apply {
                putLong(n)
                flip()
            }
            val fmt = MediaFormat.createAudioFormat("audio/opus",RATE,2)
            if (Build.VERSION.SDK_INT >= 24) fmt.setInteger(MediaFormat.KEY_PCM_ENCODING, AudioFormat.ENCODING_PCM_16BIT)
            fmt.setByteBuffer("csd-0",opusHead)
            fmt.setByteBuffer("csd-1",nanos(0L))
            fmt.setByteBuffer("csd-2",nanos(80_000_000L))
            val codec = MediaCodec.createDecoderByType("audio/opus")
            decoder = codec
            codec.configure(fmt,null,null,0)
            codec.start()
        }
    }

    fun offer(bytes: ByteArray, length: Int, sequence: Long) {
        if (mode == 2) {
            play(ByteBuffer.wrap(bytes,0,length))
            return
        }
        val codec = decoder ?: return
        // Drain between retries; do not hang indefinitely when the device is busy.
        val deadline = System.nanoTime()+100_000_000L
        var index: Int
        do {
            drain()
            index = codec.dequeueInputBuffer(5000)
        } while (index < 0 && active.get() && System.nanoTime() < deadline)
        if (index < 0) { dropped++; return }
        val input = codec.getInputBuffer(index) ?: error("No audio input buffer")
        input.clear()
        require(input.capacity() >= length) { "Audio packet too large for decoder" }
        input.put(bytes,0,length)
        codec.queueInputBuffer(index,0,length,sequence*20_000L,0)
        drain()
    }

    fun drain() {
        val codec = decoder ?: return
        repeat(12) {
            val index = codec.dequeueOutputBuffer(info,0)
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                val f = codec.outputFormat
                require(f.getInteger(MediaFormat.KEY_CHANNEL_COUNT) == 2 &&
                    f.getInteger(MediaFormat.KEY_SAMPLE_RATE) == RATE) { "Unexpected decoded audio format $f" }
                if (Build.VERSION.SDK_INT >= 24 && f.containsKey(MediaFormat.KEY_PCM_ENCODING)) {
                    require(f.getInteger(MediaFormat.KEY_PCM_ENCODING) == AudioFormat.ENCODING_PCM_16BIT) {
                        "Decoder did not output PCM16"
                    }
                }
            } else if (index >= 0) {
                try {
                    if (info.size > 0 && (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0) {
                        val buffer = codec.getOutputBuffer(index) ?: error("No decoded audio buffer")
                        buffer.position(info.offset)
                        buffer.limit(info.offset+info.size)
                        play(buffer)
                    }
                } finally {
                    codec.releaseOutputBuffer(index,false)
                }
            } else return
        }
    }

    private fun play(data: ByteBuffer) {
        val sink = track ?: return
        if (!active.get()) return
        if (!playing) {
            sink.play()
            playing = true
        }
        // Nonblocking writes and a hard deadline prevent unlimited app-side buffering.
        val deadline = System.nanoTime()+60_000_000L
        while (data.hasRemaining() && active.get() && System.nanoTime() < deadline) {
            val n = sink.write(data,data.remaining(),AudioTrack.WRITE_NON_BLOCKING)
            check(n >= 0) { "AudioTrack write error $n" }
            if (n == 0) Thread.sleep(2) else written += n.toLong()
        }
        if (data.hasRemaining()) dropped++
    }

    fun close() {
        decoder?.let {
            try { it.stop() } catch (_: Exception) {}
            try { it.release() } catch (_: Exception) {}
        }
        decoder = null
        track?.let {
            try { it.pause() } catch (_: Exception) {}
            try { it.flush() } catch (_: Exception) {}
            try { it.release() } catch (_: Exception) {}
        }
        track = null
    }
}
