package io.github.kream0.hyperspace

/**
 * Hides what must not leave the phone in a log line: network addresses and pairing strings.
 */
object LogMask {
    private val pairing = Regex("""hs1\.\S+""", RegexOption.IGNORE_CASE)
    private val ipv4 = Regex("""(?<![0-9.])(?:\d{1,3}\.){3}\d{1,3}(?![0-9])""")

    // A run of hex groups and colons, maybe ending in an IPv4 part or a zone (%wlan0).
    // It is an address only when it holds "::" or has all eight groups, so that times
    // such as 12:34:56 stay as they are.
    private val ipv6 = Regex(
        """(?<![0-9A-Za-z:.])(?:[0-9A-Fa-f]{0,4}:){2,7}(?:(?:\d{1,3}\.){3}\d{1,3}|[0-9A-Fa-f]{1,4})?(?:%[0-9A-Za-z_.\-]+)?(?![0-9A-Za-z:])""",
    )

    fun mask(line: String): String {
        var s = pairing.replace(line, "hs1.<hidden>")
        s = ipv6.replace(s) { m ->
            val core = m.value.substringBefore('%')
            val colons = core.count { it == ':' }
            val full = colons == 7 || (colons == 6 && core.contains('.'))
            if (core.contains("::") || full) "<address>" else m.value
        }
        s = ipv4.replace(s, "<address>")
        return s
    }
}

/** The last lines of the session log, in memory only. Thread safe. */
class LogBuffer(private val capacity: Int) {
    private val lines = ArrayDeque<String>(capacity)

    @Synchronized
    fun add(line: String) {
        if (lines.size >= capacity) lines.removeFirst()
        lines.addLast(line)
    }

    @Synchronized
    fun snapshot(): List<String> = lines.toList()

    @Synchronized
    fun clear() = lines.clear()
}

/** The app's log: what the library prints, plus the app's own notes. Never saved. */
object AppLog {
    private const val CAPACITY = 500
    private val buffer = LogBuffer(CAPACITY)

    /** A line from the library. */
    fun line(text: String) = buffer.add(text)

    /** A note from the app itself. */
    fun note(text: String) = buffer.add("[app] $text")

    fun lines(): List<String> = buffer.snapshot()

    /** The whole log, with addresses and pairing strings hidden. */
    fun maskedText(): String = lines().joinToString("\n") { LogMask.mask(it) }
}
