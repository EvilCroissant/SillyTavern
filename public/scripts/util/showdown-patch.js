/**
 * Restores independent HTML spans in one pass. Tags with nested placeholders
 * or replacement syntax still need Showdown's ordered replacements.
 * @param {string} text
 * @param {string[]} spans
 * @returns {string|null}
 */
function restoreIndependentSpans(text, spans) {
    if (spans.length < 16) return null;
    for (const span of spans) {
        if (typeof span !== 'string' || !span.startsWith('<') || !span.endsWith('>') || span.includes('¨C') || span.includes('$')) {
            return null;
        }
    }

    const restored = new Set();
    return text.replace(/¨C(0|[1-9]\d*)C/g, (placeholder, number) => {
        const index = Number(number);
        if (index >= spans.length || restored.has(index)) return placeholder;
        restored.add(index);
        return spans[index];
    });
}

/**
 * Patches showdown to unrestrictedly unhash HTML spans.
 * @param {import('showdown')} showdown The showdown object to patch
 */
export function addShowdownPatch(showdown) {
    showdown.subParser('unhashHTMLSpans', function (text, options, globals) {
        'use strict';
        text = globals.converter._dispatch('unhashHTMLSpans.before', text, options, globals);
        const restored = restoreIndependentSpans(text, globals.gHtmlSpans);
        if (restored !== null) {
            return globals.converter._dispatch('unhashHTMLSpans.after', restored, options, globals);
        }

        for (var i = 0; i < globals.gHtmlSpans.length; ++i) {
            var repText = globals.gHtmlSpans[i],
                // limiter to prevent infinite loop (assume 10 as limit for recurse)
                limit = 0;

            while (/¨C(\d+)C/.test(repText)) {
                var num = RegExp.$1;
                repText = repText.replace('¨C' + num + 'C', globals.gHtmlSpans[num]);
                if (limit === 10000) {
                    console.error('maximum nesting of 10000 spans reached!!!');
                    break;
                }
                ++limit;
            }
            text = text.replace('¨C' + i + 'C', repText);
        }

        text = globals.converter._dispatch('unhashHTMLSpans.after', text, options, globals);
        return text;
    });
}
