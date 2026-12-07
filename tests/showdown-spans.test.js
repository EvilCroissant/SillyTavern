import { expect, jest, test } from '@jest/globals';
import { addShowdownPatch } from '../public/scripts/util/showdown-patch.js';

function restore(text, gHtmlSpans) {
    let parser;
    addShowdownPatch({ subParser: (_name, handler) => { parser = handler; } });
    const dispatch = jest.fn((_event, value) => value);
    const result = parser(text, {}, { gHtmlSpans, converter: { _dispatch: dispatch } });
    expect(dispatch.mock.calls.map(([event]) => event)).toEqual(['unhashHTMLSpans.before', 'unhashHTMLSpans.after']);
    return result;
}

test('restores independent HTML spans in one pass while preserving duplicates and unknown IDs', () => {
    const spans = Array.from({ length: 24 }, (_, index) => `<i data-test="${index}">`);
    const tokens = spans.map((_, index) => `¨C${index}C`).reverse();
    const text = '¨C999C ¨C01C ' + tokens.join(' ') + ' ¨C0C';
    const expected = '¨C999C ¨C01C ' + spans.toReversed().join(' ') + ' ¨C0C';
    expect(restore(text, spans)).toBe(expected);
});

test('retains native ordering for nested spans and replacement syntax', () => {
    const spans = Array.from({ length: 24 }, () => '<b>');
    spans[0] = '<span>¨C2C</span>';
    spans[1] = '<em>$&</em>';
    expect(restore('¨C0C ¨C1C ¨C2C', spans)).toBe('<span><b></span> <em>¨C1C</em> <b>');
});
