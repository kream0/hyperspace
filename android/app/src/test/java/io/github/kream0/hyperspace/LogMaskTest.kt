package io.github.kream0.hyperspace

import org.junit.Assert.assertEquals
import org.junit.Test

class LogMaskTest {
    @Test
    fun masksIpv4WithAndWithoutPort() {
        assertEquals("connected to <address>:443", LogMask.mask("connected to 192.0.2.1:443"))
        assertEquals("from <address> and <address>.", LogMask.mask("from 198.51.100.7 and 203.0.113.250."))
    }

    @Test
    fun masksIpv6Forms() {
        assertEquals("peer [<address>]:443", LogMask.mask("peer [2001:db8::1]:443"))
        assertEquals("link <address> up", LogMask.mask("link fe80::1%wlan0 up"))
        assertEquals("loopback <address>", LogMask.mask("loopback ::1"))
        assertEquals("full <address>", LogMask.mask("full 2001:db8:0:0:0:0:0:1"))
        assertEquals("mapped <address>", LogMask.mask("mapped ::ffff:192.0.2.1"))
    }

    @Test
    fun keepsTimesVersionsAndRustPaths() {
        val line = "12:34:56 hyperspace_bridge::link: version 0.6.0 ready at 12:34:56.789"
        assertEquals(line, LogMask.mask(line))
    }

    @Test
    fun hidesPairingStrings() {
        assertEquals("got hs1.<hidden> here", LogMask.mask("got hs1.EXAMPLE-not-a-real-one here"))
        assertEquals("HS1.<hidden>", LogMask.mask("HS1.EXAMPLE").replace("hs1.", "HS1."))
        assertEquals("hs1.<hidden>", LogMask.mask("hs1.EXAMPLE"))
    }

    @Test
    fun logBufferKeepsTheLastLines() {
        val b = LogBuffer(3)
        for (i in 1..5) b.add("line $i")
        assertEquals(listOf("line 3", "line 4", "line 5"), b.snapshot())
        b.clear()
        assertEquals(emptyList<String>(), b.snapshot())
    }
}
