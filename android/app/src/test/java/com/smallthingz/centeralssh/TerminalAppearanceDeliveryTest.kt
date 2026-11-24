package com.smallthingz.centeralssh

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

/** Delivery and JSON contract checks; WebView/native rendering is qualified separately. */
class TerminalAppearanceDeliveryTest {
    private val dark = TerminalAppearance(
        background = 0xff111214.toInt(),
        foreground = 0xfff1f2f4.toInt(),
        accent = 0xff68c5d0.toInt(),
        selection = 0xff294349.toInt(),
        dark = true,
        fontSize = 15f,
        lineHeight = 1.2f,
        fontWeight = 400,
    )

    @Test fun readinessReplaysOnlyTheLatestPendingAppearance() {
        val applied = mutableListOf<TerminalAppearance>()
        val delivery = TerminalAppearanceDelivery(applied::add)
        val first = dark
        val second = dark.copy(fontSize = 18f)
        val latest = second.copy(background = 0xfffafafa.toInt(), foreground = 0xff16171a.toInt(), dark = false)

        delivery.update(first)
        delivery.update(second)
        delivery.update(latest)
        assertTrue(applied.isEmpty())

        delivery.pageReady()
        assertEquals(listOf(latest), applied)
    }

    @Test fun readinessBeforeTheFirstHostUpdateAppliesThatUpdateImmediately() {
        val applied = mutableListOf<TerminalAppearance>()
        val delivery = TerminalAppearanceDelivery(applied::add)

        delivery.pageReady()
        assertTrue(applied.isEmpty())
        delivery.update(dark)

        assertEquals(listOf(dark), applied)
    }

    @Test fun duplicateReadyAndEqualValuesNeverRepeatDelivery() {
        val applied = mutableListOf<TerminalAppearance>()
        val delivery = TerminalAppearanceDelivery(applied::add)

        delivery.update(dark)
        delivery.update(dark.copy())
        delivery.pageReady()
        delivery.pageReady()
        delivery.update(dark.copy())

        assertEquals(listOf(dark), applied)
        val changed = dark.copy(fontSize = 17f)
        delivery.update(changed)
        delivery.update(changed.copy())
        delivery.pageReady()
        assertEquals(listOf(dark, changed), applied)
    }

    @Test fun paletteAndTypographyChangesApplyEvenWhenDarkModeDoesNotChange() {
        val applied = mutableListOf<TerminalAppearance>()
        val delivery = TerminalAppearanceDelivery(applied::add)
        delivery.pageReady()

        val updates = listOf(
            dark,
            dark.copy(background = 0xff20252b.toInt()),
            dark.copy(foreground = 0xffdddddd.toInt()),
            dark.copy(accent = 0xffa3d18a.toInt()),
            dark.copy(selection = 0xff493a24.toInt()),
            dark.copy(fontSize = 22.5f),
            dark.copy(lineHeight = 1.45f),
            dark.copy(fontWeight = 600),
        )
        updates.forEach(delivery::update)

        assertTrue(updates.all { it.dark })
        assertEquals(updates, applied)
    }

    @Test fun closingBeforeReadinessDiscardsPendingAppearancePermanently() {
        val applied = mutableListOf<TerminalAppearance>()
        val delivery = TerminalAppearanceDelivery(applied::add)
        delivery.update(dark)

        delivery.close()
        delivery.close()
        delivery.pageReady()
        delivery.update(dark.copy(fontSize = 21f))
        delivery.pageReady()

        assertTrue(applied.isEmpty())
    }

    @Test fun closingAfterReadinessPreventsAnyLaterHostUpdate() {
        val applied = mutableListOf<TerminalAppearance>()
        val delivery = TerminalAppearanceDelivery(applied::add)
        delivery.pageReady()
        delivery.update(dark)

        delivery.close()
        delivery.update(dark.copy(dark = false, foreground = 0xff121212.toInt()))
        delivery.pageReady()
        delivery.close()

        assertEquals(listOf(dark), applied)
    }

    @Test fun jsonCarriesEffectiveColorsAndNumericTypeMetrics() {
        val effective = TerminalAppearance(
            background = 0xff000005.toInt(),
            foreground = 0xffabcdef.toInt(),
            accent = 0x80123456.toInt(),
            selection = 0x00010203,
            dark = false,
            fontSize = 22.5f,
            lineHeight = 1.375f,
            fontWeight = 600,
        )
        val value = JSONObject(effective.json())

        assertEquals(setOf("background", "foreground", "accent", "selection", "dark",
            "fontSize", "lineHeight", "fontWeight"), value.keys().asSequence().toSet())
        assertEquals("#000005", value.getString("background"))
        assertEquals("#abcdef", value.getString("foreground"))
        assertEquals("#123456", value.getString("accent"))
        assertEquals("#010203", value.getString("selection"))
        assertFalse(value.getBoolean("dark"))
        assertTrue(value.get("dark") is Boolean)
        assertTrue(value.get("fontSize") is Number)
        assertTrue(value.get("lineHeight") is Number)
        assertTrue(value.get("fontWeight") is Number)
        assertEquals(22.5, value.getDouble("fontSize"), 0.0)
        assertEquals(1.375, value.getDouble("lineHeight"), 0.0)
        assertEquals(600, value.getInt("fontWeight"))
        assertTrue(JSONObject(dark.json()).getBoolean("dark"))
    }

    @Test fun invalidTypeMetricsAreRejectedBeforeJsonOrDelivery() {
        for (size in listOf(Float.NaN, Float.POSITIVE_INFINITY, Float.NEGATIVE_INFINITY, 0f, -1f)) {
            assertThrows("fontSize=" + size, IllegalArgumentException::class.java) {
                dark.copy(fontSize = size)
            }
        }
        for (height in listOf(Float.NaN, Float.POSITIVE_INFINITY, Float.NEGATIVE_INFINITY, 0f, 0.99f, -1f)) {
            assertThrows("lineHeight=" + height, IllegalArgumentException::class.java) {
                dark.copy(lineHeight = height)
            }
        }
        for (weight in listOf(99, 901, Int.MIN_VALUE, Int.MAX_VALUE)) {
            assertThrows("fontWeight=" + weight, IllegalArgumentException::class.java) {
                dark.copy(fontWeight = weight)
            }
        }

        assertEquals(100, dark.copy(fontWeight = 100, lineHeight = 1f).fontWeight)
        assertEquals(900, dark.copy(fontWeight = 900, fontSize = 0.5f).fontWeight)
    }
}
