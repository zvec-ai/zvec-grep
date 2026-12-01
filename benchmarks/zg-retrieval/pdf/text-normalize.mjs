// Text matching preserves lexical tokens, numbers and punctuation. It is
// deliberately retains content that affects exact text containment.
export function visibleSource(text) {
  return (
    text
      .replace(/^\s*#{1,6}\s+/gm, "")
      .replace(/\[([^\]]*)\]\((?:[^()\s]|\([^()]*\))*\)/g, "$1")
      .replace(/<\/?(?:sup|sub|u|em|strong|b|i)\b[^>]*>/gi, "")
      .replace(/<(?:br|\/p)\s*\/?\s*>/gi, " ")
      .replace(/&nbsp;/gi, " ")
      .replace(/&amp;/gi, "&")
      .replace(/&lt;/gi, "<")
      .replace(/&gt;/gi, ">")
      .replace(/&quot;/gi, '"')
      .replace(/&#39;|&apos;/gi, "'")
      .replace(/\*\*([^*]+)\*\*/g, "$1")
      .replace(/(?<!\w)\*([^*\n]+)\*(?!\w)/g, "$1")
      // Only alphabetic list items: do not erase a numeric negative sign.
      .replace(/^\s*[-*+]\s+(?=[\p{L}])/gmu, "")
      .replace(/^\s*-{3,}\s*$/gm, "")
  );
}

export function textTokens(text, { source = false } = {}) {
  let s = source ? visibleSource(text) : text;
  s = s
    .normalize("NFKC")
    .toLowerCase()
    .replace(/[‘’‚‛]/g, "'")
    .replace(/[“”„‟]/g, '"')
    .replace(/[‐‑‒–—−]/g, "-")
    .replace(/\u00ad/g, "")
    .replace(/[•●▪]/g, " ");
  // Alphabetic compounds / line-end hyphenation only; numeric signs and
  // ranges remain intact. Whitespace is otherwise handled by tokenization.
  s = s.replace(/(?<=\p{L})-\s*(?=\p{L})/gu, "");
  // English thousands separators, without collapsing decimal points.
  s = s.replace(/(?<![\p{L}\d])\d{1,3}(?:[ ,\u00a0]\d{3})+(?!\d)/gu, (m) =>
    m.replace(/[ ,\u00a0]/g, ""),
  );
  return s.match(/\p{L}+(?:'\p{L}+)*|\d+(?:[.,]\d+)*|[^\s]/gu) ?? [];
}

export function tokenString(tokens) {
  return "\u001f" + tokens.join("\u001f") + "\u001f";
}
export function containsTokens(source, gold) {
  return gold.length > 0 && tokenString(source).includes(tokenString(gold));
}

/** Each distinct PDF span needs its own non-overlapping occurrence in Source. */
export function matchSpans(source, spans) {
  if (spans.some((s) => !s.length))
    return { status: "unknown", reason: "empty_normalized_span" };
  const options = spans.map((span, index) => {
    const ranges = [];
    for (let start = 0; start + span.length <= source.length; start++) {
      if (span.every((t, offset) => source[start + offset] === t))
        ranges.push([start, start + span.length]);
    }
    return { index, ranges, length: span.length };
  });
  const missing = options.filter((o) => !o.ranges.length).map((o) => o.index);
  if (missing.length) return { status: "miss", missing_spans: missing };
  options.sort(
    (a, b) => a.ranges.length - b.ranges.length || b.length - a.length,
  );
  let nodes = 0,
    exhausted = false;
  const selected = [];
  function search(depth) {
    if (++nodes > 50000) {
      exhausted = true;
      return false;
    }
    if (depth === options.length) return true;
    for (const range of options[depth].ranges) {
      if (selected.some((s) => range[0] < s.range[1] && range[1] > s.range[0]))
        continue;
      selected.push({ span: options[depth].index, range });
      if (search(depth + 1)) return true;
      selected.pop();
    }
    return false;
  }
  if (search(0))
    return {
      status: "match",
      ranges: selected.sort((a, b) => a.span - b.span),
    };
  return exhausted
    ? { status: "unknown", reason: "ambiguous_span_assignment" }
    : { status: "miss", reason: "distinct_spans_reuse_same_text" };
}
