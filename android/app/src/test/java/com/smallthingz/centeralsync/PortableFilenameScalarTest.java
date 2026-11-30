package com.smallthingz.centeralsync;

import com.ibm.icu.lang.UCharacter;
import com.ibm.icu.text.Normalizer2;
import com.ibm.icu.util.VersionInfo;
import java.util.Locale;
import org.junit.BeforeClass;
import org.junit.Test;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotEquals;

public class PortableFilenameScalarTest {
    private static final Normalizer2 NFC = Normalizer2.getNFCInstance();

    @BeforeClass
    public static void requirePinnedUnicodeData() {
        assertEquals(VersionInfo.getInstance(17, 0, 0, 0), UCharacter.getUnicodeVersion());
    }

    private static String frozenCanonical(String path) {
        return UCharacter.toLowerCase(Locale.ROOT, NFC.normalize(path).replace('\u03A3', '\u03C3'));
    }

    private static void assertEquivalent(String path) {
        // Invoke the actual package-private production object directly.
        assertEquals(path, frozenCanonical(path), PortableFilenameUnicode17.INSTANCE.canonical(path));
    }

    @Test
    public void everyUnicodeScalarMatchesFrozenStringAlgorithm() {
        int count = 0;
        for (int codePoint = 0; codePoint <= 0x10FFFF; codePoint++) {
            if (codePoint >= 0xD800 && codePoint <= 0xDFFF) continue;
            assertEquivalent(new String(Character.toChars(codePoint)));
            count++;
        }
        assertEquals(1_112_064, count);
    }

    @Test
    public void isolatedSurrogatesAndMixedUtf16Match() {
        for (int codeUnit = 0xD800; codeUnit <= 0xDFFF; codeUnit++) {
            String isolated = String.valueOf((char) codeUnit);
            assertEquivalent(isolated);
            assertEquals(isolated, PortableFilenameUnicode17.INSTANCE.canonical(isolated));
            assertEquivalent("A" + isolated + "\u0130/\u03A3");
            assertEquivalent("\u0301/" + isolated + "/Cafe\u0301");
        }
        for (String path : new String[] {
                "\uD800\uD800\uDC00", "\uDC00\uD800\uDC00", "\uD800\uDC00\uDC00",
                "\uD801\uDC00\uD800", "\uDC00\uD801\uDC00", "\uD800\u0301\uDC00",
                "\uD800/\uDC00", "\uD800\u0130\uDC00", "/\uDC00//\uD800/"
        }) {
            assertEquivalent(path);
        }
    }

    @Test
    public void contextualSequencesMatchFrozenStringAlgorithm() {
        String[] pieces = {
                "", "A", "a", "\u03A3", "\u03C3", "\u03C2", "\u0130", "I", "\u0131",
                "\u0301", "\u0307", "\u0323", "\u0345", "\u200D", "'", "\u1100",
                "\u1161", "\u11A8", "\uAC00", "\0", "/", "\\", "\u2044", "\u2215",
                "\uFF0F", "\u00DF", "\u1E9E", "\uD801\uDC00", "\u212A",
                "\u1C89", "\u1C8A", "\uD801\uDDD2", "\uD801\uDDC9", "\uA7CE", "\uA7CF"
        };
        for (String first : pieces) {
            for (String middle : pieces) {
                for (String last : pieces) {
                    assertEquivalent(first + middle + last);
                }
            }
        }
        for (String path : new String[] {
                "A\u03A3\u0301\u200D'", "A\u03A3\u0301\u200D'A",
                "A\u0301\u200D'\u03A3", "A\u0301\u200D'\u03A3A",
                "\u03A3\u0323\u0301/\u0130\u0323\u0301/J\u030C",
                "Cafe\u0301/\u1100\u1161\u11A8/\u039F\u03A3\0\u03C2"
        }) {
            assertEquivalent(path);
        }
    }

    @Test
    public void shortAndLongStringPathsMatch() {
        // ICU's frozen string implementation changes strategy after 100 UTF-16 units.
        for (int length : new int[] {99, 100, 101, 255, 4096}) {
            assertEquivalent("a".repeat(length - 1) + "\u0130");
            assertEquivalent("a".repeat(length - 1) + "\u03A3");
            assertEquivalent("a".repeat(length - 2) + "\uD801\uDC00");
            assertEquivalent("\u00E9".repeat(length));
            assertEquivalent("e\u0301".repeat(length));
            assertEquivalent("\u00E9\uD801\uDC28".repeat(length) + "A");
            assertEquivalent("\u00E9\uD801\uDC28".repeat(length) + "\u0130");
            assertEquivalent("\u00E9\uD801\uDC28".repeat(length) + "\uD801\uDC00");
        }
    }

    @Test
    public void normalizationOrderExpansionAndShiftedParentsArePreserved() {
        for (String[] example : new String[][] {
                {"", ""},
                {"ASCII/Name", "ascii/name"},
                {"I\u0307", "i\u0307"},
                {"J\u030C", "j\u030C"},
                {"\u039F\u03A3", "\u03BF\u03C3"},
                {"\u03BF\u03C2", "\u03BF\u03C2"},
                {"\u1E9E/\u00DF/SS", "\u00DF/\u00DF/ss"},
                {"\uD801\uDC00", "\uD801\uDC28"}
        }) {
            assertEquivalent(example[0]);
            assertEquals(example[1], PortableFilenameUnicode17.INSTANCE.canonical(example[0]));
        }
        assertNotEquals(PortableFilenameUnicode17.INSTANCE.canonical("J\u030C"),
                PortableFilenameUnicode17.INSTANCE.canonical("\u01F0"));
        for (String path : new String[] {
                "\u0130/Cafe\u0301/\u1100\u1161\u11A8/\uD801\uDDD2\u0307/\uD801\uDC00/Leaf",
                "/\u0130//Cafe\u0301/\uD800/\uDC00/",
                "\uD801\uDC00/\u039F\u03A3/\u03BF\u03C2/\u0301/Leaf",
                "A\uFF0FB/A\u2215B/A\u2044B/\u0130/Leaf"
        }) {
            assertEquivalent(path);
            String identity = PortableFilenameUnicode17.INSTANCE.canonical(path);
            int identitySlash = -1;
            int parents = 0;
            for (int rawSlash = path.indexOf('/'); rawSlash >= 0; rawSlash = path.indexOf('/', rawSlash + 1)) {
                identitySlash = identity.indexOf('/', identitySlash + 1);
                String parent = path.substring(0, rawSlash);
                assertEquivalent(parent);
                assertEquals(parent, frozenCanonical(parent), identity.substring(0, identitySlash));
                parents++;
            }
            assertEquals(parents, identity.chars().filter(value -> value == '/').count());
        }
    }
}
