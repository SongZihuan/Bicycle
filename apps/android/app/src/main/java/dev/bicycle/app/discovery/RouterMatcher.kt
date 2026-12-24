package dev.bicycle.app.discovery

/**
 * Decides whether a discovered router can be adopted automatically.
 *
 * mDNS is only a hint, never trust (docs/architecture.md §8): a candidate is
 * accepted only when its identity agrees with the saved pairing. A known
 * identity that disagrees is a hard reject, even if another identity matches.
 */
object RouterMatcher {
    /**
     * True when [candidate] matches [routerId] or [fingerprint].
     *
     * At least one identity must be known on both sides and equal; when both
     * sides know an identity they must agree.
     */
    fun matches(candidate: RouterCandidate, routerId: String, fingerprint: String): Boolean {
        val idKnown = routerId.isNotEmpty() && candidate.routerId.isNotEmpty()
        if (idKnown && candidate.routerId != routerId) return false
        val fingerprintKnown =
            fingerprint.isNotEmpty() && candidate.fingerprint.isNotEmpty()
        if (fingerprintKnown && candidate.fingerprint != fingerprint) return false
        return idKnown || fingerprintKnown
    }
}
