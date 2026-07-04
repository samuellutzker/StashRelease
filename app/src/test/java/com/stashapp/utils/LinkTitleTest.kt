package com.stashapp.utils

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * TEST-6: the pure HTML-title parsing in [LinkTitle.rawTitle] — precedence, attribute order,
 * case-insensitivity. The network fetch and android.text.Html entity-decode are thin wrappers
 * around this and aren't JVM-testable without Robolectric.
 */
class LinkTitleTest {

    @Test fun prefers_og_title_over_title_tag() {
        val html = """
            <head>
              <title>Generic Site Name</title>
              <meta property="og:title" content="The Real Article Title">
            </head>
        """.trimIndent()
        assertEquals("The Real Article Title", LinkTitle.rawTitle(html))
    }

    @Test fun falls_back_to_twitter_title_then_title_tag() {
        val twitter = """<meta name="twitter:title" content="Tweet Title"><title>ignored</title>"""
        assertEquals("Tweet Title", LinkTitle.rawTitle(twitter))

        val onlyTitle = "<title>Just A Title</title>"
        assertEquals("Just A Title", LinkTitle.rawTitle(onlyTitle))
    }

    @Test fun handles_content_before_property_attribute_order() {
        val html = """<meta content="Reversed Order" property="og:title">"""
        assertEquals("Reversed Order", LinkTitle.rawTitle(html))
    }

    @Test fun is_case_insensitive_on_tag_names() {
        assertEquals("Upper", LinkTitle.rawTitle("<TITLE>Upper</TITLE>"))
    }

    @Test fun title_tag_with_attributes_is_matched() {
        assertEquals("With Attrs", LinkTitle.rawTitle("""<title data-x="1">With Attrs</title>"""))
    }

    @Test fun null_when_no_title_present() {
        assertNull(LinkTitle.rawTitle("<html><body>no title here</body></html>"))
    }

    @Test fun blank_title_tag_is_ignored() {
        // An empty <title></title> with no meta tags yields null (blank isn't a usable title).
        assertNull(LinkTitle.rawTitle("<head><title>   </title></head>"))
    }
}
