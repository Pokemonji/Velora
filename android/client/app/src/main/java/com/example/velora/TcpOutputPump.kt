package com.example.velora

// One worker per running codec. The receiver owns input and lifecycle, and
// must join this worker before stopping the codec. poll must use a finite wait.
internal class TcpOutputPump(poll: () -> Unit) : AutoCloseable {
    @Volatile private var stopping = false
    @Volatile private var failure: Exception? = null
    private val worker = Thread({
        try {
            while (!stopping) poll()
        } catch (e: Exception) {
            failure = e
        }
    }, "Velora-TCP-output").apply { start() }

    fun checkHealth() {
        failure?.let { throw IllegalStateException("TCP decoder output failed: ${it.message}", it) }
    }

    override fun close() {
        stopping = true
        var interrupted = false
        while (worker.isAlive) {
            try {
                worker.join()
            } catch (_: InterruptedException) {
                interrupted = true
            }
        }
        if (interrupted) Thread.currentThread().interrupt()
    }
}
