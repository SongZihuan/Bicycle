package dev.bicycle.app.discovery

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RouterMatcherTest {
    private fun candidate(
        routerId: String = "r1",
        fingerprint: String = "sha256:aa",
    ) = RouterCandidate("PC", "http://192.168.1.10:8444", routerId, fingerprint, 2)

    @Test
    fun requires_an_identity_known_on_both_sides() {
        assertFalse(RouterMatcher.matches(candidate(routerId = "", fingerprint = ""), "", ""))
        assertTrue(RouterMatcher.matches(candidate(), "r1", ""))
        assertTrue(RouterMatcher.matches(candidate(routerId = ""), "", "sha256:aa"))
    }

    @Test
    fun a_known_identity_that_disagrees_is_a_hard_reject() {
        assertFalse(RouterMatcher.matches(candidate(routerId = "r2"), "r1", ""))
        assertFalse(RouterMatcher.matches(candidate(fingerprint = "sha256:bb"), "r1", "sha256:aa"))
        // Even when another identity would match.
        assertFalse(
            RouterMatcher.matches(candidate(routerId = "r1", fingerprint = "sha256:bb"), "r1", "sha256:aa"),
        )
    }
}
