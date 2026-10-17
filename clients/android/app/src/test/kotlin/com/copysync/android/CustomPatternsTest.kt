package com.copysync.android

import com.copysync.android.net.Privacy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * I-M3: user-defined privacy regexes on Android (parity with desktop
 * `custom_patterns` / server `privacy.CompilePatterns`). Plain JVM, no Android APIs.
 */
class CustomPatternsTest {
    @Test
    fun customPatternMakesMatchingTextSensitive() {
        val custom = Privacy.compileCustom("(?i)api[_-]?key\n^SECRET-")
        assertEquals(2, custom.size)
        assertEquals(Privacy.Sensitivity.CUSTOM, Privacy.classify("my API_KEY is here", custom))
        assertEquals(Privacy.Sensitivity.CUSTOM, Privacy.classify("SECRET-abc", custom))
        assertNull(Privacy.classify("just a normal sentence", custom))
        // Same text without the custom list is not sensitive.
        assertNull(Privacy.classify("my API_KEY is here"))
    }

    @Test
    fun invalidRegexLineIsSkippedWithoutThrowing() {
        val raw = "valid-\\d+\n[unclosed\n\n   \n(?i)token"
        val custom = Privacy.compileCustom(raw)
        assertEquals(2, custom.size)
        assertEquals(Privacy.Sensitivity.CUSTOM, Privacy.classify("valid-123", custom))
        assertEquals(Privacy.Sensitivity.CUSTOM, Privacy.classify("Bearer TOKEN", custom))
        assertNull(Privacy.classify("[unclosed", custom))

        val inv = Privacy.firstInvalidCustom(raw)
        assertNotNull(inv)
        assertEquals("[unclosed", inv!!.first)
        assertNull(Privacy.firstInvalidCustom("ok\n\n(?i)fine"))
    }

    @Test
    fun emptyAndBlankSettingYieldNoPatterns() {
        assertEquals(0, Privacy.compileCustom("").size)
        assertEquals(0, Privacy.compileCustom("\n  \n").size)
        assertNull(Privacy.firstInvalidCustom(""))
    }
}
