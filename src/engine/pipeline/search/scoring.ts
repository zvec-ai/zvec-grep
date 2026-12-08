import type {
  CodeSymbolType,
  EntityMetadata,
  MarkdownEntityMetadata,
  SearchRecallTrace,
} from "../../types.js";

/**
 * Multiplicative ranking adjustments applied on top of the RRF fusion score.
 *
 * Three properties are deliberate:
 *
 * - Nothing is ever scored below 1. Demoting a candidate asserts "this is less
 *   likely to be relevant", which needs stronger evidence than structural
 *   metadata alone; withholding a boost is the safer failure mode.
 * - Weak tiers (signature and scope) are capped strictly below the next
 *   stronger tier's single-token boost so that wide parameter lists or long
 *   module paths cannot substitute for a symbol-name hit. Symbol-name matches
 *   accumulate up to MAX_POSITION_BOOST because multi-word queries depend on
 *   combining partial hits.
 * - Code and Markdown entities both receive bounded structural boosts (symbol
 *   name/scope/signature for code; heading/breadcrumb scope for Markdown) while
 *   plain text / untyped entities stay at 1.0. This avoids suppressing
 *   documentation in mixed code-and-docs workspaces.
 *
 * This is bounded reranking, not tie-breaking. The ceiling is
 * (1 + 0.975) * 1.12 = 2.212x, so under a single RRF route (k = 60) a
 * max-boosted candidate at rank 74 can overtake a neutral candidate at rank 1
 * (2.212 / 134 > 1 / 61), while deep-tail candidates can be pruned safely.
 */

/** Query token matched the symbol name exactly (case-insensitive). */
const SYMBOL_NAME_EXACT_BOOST = 0.65;

/** Query token is a substring of the symbol name. */
const SYMBOL_NAME_PARTIAL_BOOST = 0.3;

/** Query token matched the enclosing scope (class/module the symbol lives in). */
const SCOPE_MATCH_BOOST = 0.22;

/** Query token matched the signature but neither the name nor the scope. */
const SIGNATURE_MATCH_BOOST = 0.08;

/**
 * Weight applied to matches beyond the strongest one.
 *
 * Matching several query terms is real evidence, so secondary hits contribute
 * at a discount while tiered ceilings prevent weak signals from crossing into
 * a stronger tier.
 */
const SECONDARY_MATCH_WEIGHT = 0.65;

/**
 * Ceiling on the summed position boost.
 *
 * Reached by exact/partial symbol-name evidence (and Markdown heading evidence);
 * weaker strongest-signals cap out lower. See BOOST_CEILINGS.
 */
const MAX_POSITION_BOOST = SYMBOL_NAME_EXACT_BOOST * 1.5;

/** Exact normalized Markdown heading match (full query or multi-word phrase). */
const MARKDOWN_HEADING_EXACT_BOOST = 0.65;

/** Whole-word query token match in a Markdown section heading. */
const MARKDOWN_HEADING_TOKEN_BOOST = 0.22;

/** Whole-word query token match in a Markdown breadcrumb scope. */
const MARKDOWN_SCOPE_TOKEN_BOOST = 0.12;

/**
 * Match categories, ordered weakest to strongest. The ordering is load-bearing:
 * comparing categories rather than their boost values keeps the "strongest wins"
 * logic correct even if two categories are ever calibrated to the same value.
 */
const MATCH_NONE = 0;
const MATCH_SIGNATURE = 1;
const MATCH_SCOPE = 2;
const MATCH_PARTIAL = 3;
const MATCH_EXACT = 4;

/** Boost contributed by one token for code metadata, indexed by category. */
const MATCH_BOOSTS: readonly number[] = [
  0,
  SIGNATURE_MATCH_BOOST,
  SCOPE_MATCH_BOOST,
  SYMBOL_NAME_PARTIAL_BOOST,
  SYMBOL_NAME_EXACT_BOOST,
];

/**
 * Nudges a ceiling just below the value it is derived from, so the comparison
 * stays strict under floating-point arithmetic.
 */
const STRICTLY_BELOW = 1 - 1e-9;

/**
 * Ceiling on the summed boost, indexed by the strongest category that matched.
 *
 * Signature and scope tiers are capped strictly below the next category's
 * single-token boost so no number of signature hits reaches one scope hit and
 * no number of scope hits reaches one partial symbol-name hit. Partial and
 * exact symbol-name hits share MAX_POSITION_BOOST so multi-word queries can
 * accumulate locating evidence across words.
 */
const BOOST_CEILINGS: readonly number[] = [
  0,
  SCOPE_MATCH_BOOST * STRICTLY_BELOW,
  SYMBOL_NAME_PARTIAL_BOOST * STRICTLY_BELOW,
  MAX_POSITION_BOOST,
  MAX_POSITION_BOOST,
];

/**
 * Shortest token allowed to earn a boost by substring/token containment. Exact
 * symbol-name equality is still honoured below this length.
 */
const MIN_SUBSTRING_TOKEN_LENGTH = 3;

/**
 * Cap on how many terms are scanned for substring/token matches.
 *
 * Scanning is O(candidates x terms x fields), so an oversized query — a pasted
 * stack trace or code block arriving through MCP — would otherwise dominate the
 * whole search. Longer terms are kept because they discriminate better.
 */
const MAX_SUBSTRING_TOKENS = 32;

/** Identifier-ish runs, matching how code extraction and queries tokenise. */
const IDENTIFIER_PATTERN = /[A-Za-z_$][A-Za-z0-9_$]*/g;

/** Splits CamelCase and snake_case words for Markdown heading/scope indexing. */
const CAMEL_SPLIT_PATTERN = /[A-Z]+(?=[A-Z][a-z])|[A-Z]?[a-z0-9]+|[A-Z]+/g;

/**
 * Words that carry no locating intent on their own in a code or docs search.
 *
 * Kept deliberately small and excludes verbs that double as plausible symbol
 * names (get, set, find, show).
 */
const STOP_WORDS: ReadonlySet<string> = new Set([
  "the",
  "and",
  "for",
  "with",
  "from",
  "how",
  "what",
  "where",
  "when",
  "why",
  "this",
  "that",
]);

/**
 * Language boilerplate keywords that appear in nearly every function signature
 * (`def f(self, ...)`, `func (c *T) F(ctx) error`, `export async function ...`).
 *
 * Filtered only for signature-only matches so a query containing "error" or
 * "string" still boosts symbols named `handleError` or scoped to `StringPool`,
 * without giving a blanket signature + type-prior boost to every function in a
 * Go, Python, or TypeScript repository.
 */
const SIGNATURE_SYNTAX_STOP_WORDS: ReadonlySet<string> = new Set([
  "def",
  "self",
  "cls",
  "none",
  "str",
  "int",
  "bool",
  "dict",
  "list",
  "tuple",
  "args",
  "kwargs",
  "func",
  "ctx",
  "error",
  "string",
  "interface",
  "struct",
  "function",
  "async",
  "export",
  "const",
  "return",
  "void",
  "number",
  "boolean",
  "promise",
  "readonly",
  "type",
]);

/**
 * Gentle per-symbol-type weights applied only after a structural position match.
 *
 * Kept mild (<= 1.12x) so definitions receive a modest edge over aliases/values
 * without overwhelming semantic relevance or displacing Markdown documentation
 * in mixed repositories.
 */
const SYMBOL_TYPE_WEIGHTS: Readonly<Record<CodeSymbolType, number>> = {
  function: 1.12,
  class: 1.1,
  interface: 1.05,
  module: 1.0,
  value: 1.0,
  alias: 1.0,
};

/** Applied to untyped/plain-text entities and to unmatched candidates. */
const NEUTRAL_WEIGHT = 1;

/**
 * Path patterns identifying test files across common ecosystems (Python, JS/TS,
 * Go, Rust, C/C++, Java/Kotlin/C#/Swift, Ruby, PHP).
 *
 * Test functions often have long descriptive names (`test_handle_expired_token`)
 * that match many behavioral query terms and would otherwise leapfrog the
 * actual implementation. When a query does not express test intent, test files
 * remain at neutral weight (1.0) unless the query names the exact symbol.
 */
const TEST_FILE_PATH_PATTERN =
  /(^|\/)(tests?|__tests__|testing|spec|specs)\/|(_test\.go$|\.test\.[a-z0-9]+$|\.spec\.[a-z0-9]+$|(^|\/)test_[^/]+\.py$|_test\.py$|_spec\.rb$|_test\.(cc|cpp|cxx|rs|rb|php)$)/i;

/**
 * Case-sensitive CamelCase test filename patterns for JVM / .NET / Swift / C++ /
 * PHP so production classes like `Contest.java` or `Latest.kt` are not
 * misclassified.
 */
const CAMELCASE_TEST_FILE_PATTERN =
  /((^|\/)Test[A-Z][^/]*|Tests?)\.(java|kt|cs|swift)$|Tests?\.(cc|cpp|cxx|php)$/;

/**
 * Query cues indicating the caller is intentionally looking for tests,
 * covering standalone words, `snake_case` (`test_foo`, `mock_client`), and
 * `camelCase` (`testFoo`, `AuthTest`) while avoiding false positives such as
 * `contest`, `latest`, `ModuleSpec`, or `format_spec`.
 */
const TEST_INTENT_WORD_PATTERN =
  /\b(test|tests|testing|unittest|pytest|jest|vitest|spec|specs|mock|mocks|fixture|fixtures|assert|assertion)\b/i;

const TEST_INTENT_SNAKE_PATTERN =
  /(?:^|[^A-Za-z0-9])(test|tests|testing|unittest|pytest|jest|vitest|mock|mocks|fixture|fixtures|assert|assertion)(?:$|[^A-Za-z0-9])/i;

const TEST_INTENT_CAMEL_PATTERN =
  /(?:^|[^A-Za-z0-9])(?:test|Test|mock|Mock|fixture|Fixture|assert|Assert)[A-Z]|[a-z0-9](?:Test|Tests|Mock|Mocks|Fixture|Fixtures)(?:$|[^a-z])/;

function hasExplicitTestIntent(query: string): boolean {
  return (
    TEST_INTENT_WORD_PATTERN.test(query) ||
    TEST_INTENT_SNAKE_PATTERN.test(query) ||
    TEST_INTENT_CAMEL_PATTERN.test(query)
  );
}

/**
 * The largest value rankingMultiplier can return across both code and Markdown
 * entities.
 *
 * Fusion uses this to skip candidates that cannot reach the visible window:
 * if a candidate's stock RRF score times this ceiling still falls short of the
 * worst score already guaranteed a slot, no weighting can promote it.
 *
 * A candidate that maxes out every signal lands right on the product, so it is
 * nudged up by a 1e-9 margin to protect the caller's floating-point comparison.
 */
export const MAX_RANKING_MULTIPLIER =
  Math.max(
    (NEUTRAL_WEIGHT + MAX_POSITION_BOOST) * maxSymbolTypeWeight(),
    NEUTRAL_WEIGHT + MARKDOWN_HEADING_EXACT_BOOST * 1.5,
  ) *
  (1 + 1e-9);

function maxSymbolTypeWeight(): number {
  let max = NEUTRAL_WEIGHT;
  for (const weight of Object.values(SYMBOL_TYPE_WEIGHTS)) {
    if (weight > max) {
      max = weight;
    }
  }

  return max;
}

/**
 * Escape hatch: setting this to "0" / "off" / "false" reverts fusion to stock
 * RRF ordering, so a ranking regression can be turned off by restarting the
 * process with the variable set.
 *
 * Read once at load, so changing it mid-process has no effect: fusion calls
 * into this module once per candidate, and reading process.env on every call
 * costs more than the scoring itself.
 */
const DISABLE_ENV_VAR = "ZVEC_GREP_RANKING_WEIGHTS";

let weightsEnabled = readWeightsEnabled();

function readWeightsEnabled(): boolean {
  const raw = process.env[DISABLE_ENV_VAR]?.trim().toLowerCase();

  return raw !== "0" && raw !== "off" && raw !== "false";
}

/**
 * Whether weighting is on. Fusion checks this once per search to skip the
 * cutoff computation and the whole weighting pass, rather than calling
 * rankingMultiplier() per candidate only to get 1 back.
 */
export function rankingWeightsEnabled(): boolean {
  return weightsEnabled;
}

/**
 * Re-reads the environment. Exists for tests that toggle the flag in-process;
 * production reads it once at startup.
 */
export function refreshRankingWeightsEnabled(): boolean {
  weightsEnabled = readWeightsEnabled();

  return weightsEnabled;
}

export type CandidateScoreInput = {
  metadata?: EntityMetadata;
  recall: readonly SearchRecallTrace[];
  filePath?: string | null;
};

/**
 * Per-search scratch cache passed across candidates in a single fusion pass.
 *
 * Keeps oversized queries (> MAX_CACHED_QUERY_LENGTH) tokenized once per search
 * without pinning large strings in the long-lived module-level caches.
 */
export type RankingContext = {
  readonly plans: Map<string, TokenPlan>;
};

export function createRankingContext(): RankingContext {
  return { plans: new Map<string, TokenPlan>() };
}

/**
 * Returns the multiplier to apply to a candidate's fused RRF score.
 *
 * Returns exactly 1 when there is no structural metadata to reason about, which
 * keeps plain-text / PDF / image corpora on stock RRF ordering. Code entities
 * are weighted by symbol name, scope, signature, and mild type priors; Markdown
 * sections are weighted symmetrically by heading and breadcrumb scope so docs
 * are not systematically displaced in mixed workspaces.
 */
export function rankingMultiplier(
  candidate: CandidateScoreInput,
  context?: RankingContext,
): number {
  if (!weightsEnabled) {
    return NEUTRAL_WEIGHT;
  }

  const metadata = candidate.metadata;
  if (!metadata) {
    return NEUTRAL_WEIGHT;
  }

  if (metadata.kind === "markdown") {
    if (metadata.heading == null && metadata.scope == null) {
      return NEUTRAL_WEIGHT;
    }

    const plan = queryTokens(candidate.recall, context);
    if (plan === EMPTY_PLAN) {
      return NEUTRAL_WEIGHT;
    }

    return markdownPositionBoost(metadata, plan);
  }

  if (metadata.kind !== "code") {
    return NEUTRAL_WEIGHT;
  }

  const typeWeight = symbolTypeWeight(metadata.symbolType);

  // If metadata fields are missing, no position match is possible.
  if (
    metadata.symbolName == null &&
    metadata.scope == null &&
    metadata.signature == null
  ) {
    return NEUTRAL_WEIGHT;
  }

  const plan = queryTokens(candidate.recall, context);
  if (plan === EMPTY_PLAN) {
    return NEUTRAL_WEIGHT;
  }

  // Test files with long descriptive test names (`test_foo_bar_baz`) otherwise
  // collect multi-word partial boosts and displace production implementations.
  // Keep them neutral unless the query signals test intent, while still
  // honouring an exact symbol-name lookup without extra type-prior inflation.
  if (
    candidate.filePath != null &&
    !plan.hasTestIntent &&
    isTestFilePath(candidate.filePath)
  ) {
    const symbolName = lowered(metadata.symbolName);
    if (
      symbolName !== undefined &&
      exactSymbolNameToken(symbolName, plan) !== undefined
    ) {
      return NEUTRAL_WEIGHT + SYMBOL_NAME_EXACT_BOOST;
    }

    return NEUTRAL_WEIGHT;
  }

  const boost = codePositionBoost(metadata, plan);
  // Condition symbol-type prior on having at least one structural match:
  // an unanchored code function should not displace closer semantic matches
  // purely by virtue of being a function.
  if (boost === NEUTRAL_WEIGHT) {
    return NEUTRAL_WEIGHT;
  }

  return boost * typeWeight;
}

/**
 * Collects the distinct lowercased tokens across every route that recalled this
 * candidate. Routes share the same user query in practice, but a plan may carry
 * several rewrites and each of them is a legitimate source of match evidence.
 *
 * The result is memoised on the set of matched queries rather than recomputed
 * per candidate: fusion calls this once for each of hundreds of candidates, and
 * nearly all of them were found by the same two or three routes.
 */
function queryTokens(
  recall: readonly SearchRecallTrace[],
  context?: RankingContext,
): TokenPlan {
  let single: string | undefined;
  let queries: string[] | undefined;

  for (const trace of recall) {
    if (!trace.found || trace.query === undefined) {
      continue;
    }

    if (queries !== undefined) {
      if (!queries.includes(trace.query)) {
        queries.push(trace.query);
      }
    } else if (single === undefined) {
      single = trace.query;
    } else if (trace.query !== single) {
      queries = [single, trace.query];
    }
  }

  if (queries === undefined) {
    // Every route carried the same query (or there was none at all).
    return single === undefined
      ? EMPTY_PLAN
      : tokenPlanForQuery(single, context);
  }

  queries.sort();

  // Prefix single vs multi-query keys and serialize multi-query arrays with
  // JSON.stringify so raw control characters (including NUL) in a single query
  // can never collide with a multi-route query set and poison normalizedQueries.
  return tokenPlanForQueries(`n:${JSON.stringify(queries)}`, queries, context);
}

/**
 * The query terms a candidate is scored against, precomputed once per query.
 */
type TokenPlan = {
  /** Every term, for exact symbol-name comparison. */
  readonly all: ReadonlySet<string>;
  /** Terms eligible for substring/token matching, in iteration order. */
  readonly substring: readonly string[];
  /** Normalized whitespace-collapsed queries for Markdown heading equality. */
  readonly normalizedQueries: readonly string[];
  /** Whether any matched route query expresses explicit test intent. */
  readonly hasTestIntent: boolean;
};

const EMPTY_PLAN: TokenPlan = {
  all: new Set<string>(),
  substring: [],
  normalizedQueries: [],
  hasTestIntent: false,
};

const tokenPlanCache = new Map<string, TokenPlan>();

/** Bounds the memo so a long-lived daemon cannot accumulate queries forever. */
const TOKEN_PLAN_CACHE_LIMIT = 512;

/** Cap on query string length stored in the multi-entry global caches. */
const MAX_CACHED_QUERY_LENGTH = 4096;

/**
 * Cap on single-slot ephemeral caching for oversized queries (e.g. a pasted
 * stack trace) when callers invoke rankingMultiplier() in a tight loop without
 * passing a per-search RankingContext. Bounds the retained key to <= 65,536
 * UTF-16 code units; never populated when a per-search RankingContext is given.
 */
const MAX_EPHEMERAL_QUERY_LENGTH = 65536;

let lastOversizedKey: string | undefined;
let lastOversizedPlan: TokenPlan | undefined;

function tokenPlanForQuery(query: string, context?: RankingContext): TokenPlan {
  return lookupOrBuildTokenPlan(`1:${query}`, [query], context);
}

function tokenPlanForQueries(
  key: string,
  queries: readonly string[],
  context?: RankingContext,
): TokenPlan {
  return lookupOrBuildTokenPlan(key, queries, context);
}

function lookupOrBuildTokenPlan(
  key: string,
  queries: readonly string[],
  context?: RankingContext,
): TokenPlan {
  const fromContext = context?.plans.get(key);
  if (fromContext !== undefined) {
    return fromContext;
  }

  if (key.length > MAX_CACHED_QUERY_LENGTH) {
    if (
      context === undefined &&
      key === lastOversizedKey &&
      lastOversizedPlan !== undefined
    ) {
      return lastOversizedPlan;
    }

    const plan = buildTokenPlan(queries);
    if (context !== undefined) {
      context.plans.set(key, plan);
    } else if (key.length <= MAX_EPHEMERAL_QUERY_LENGTH) {
      lastOversizedKey = key;
      lastOversizedPlan = plan;
    }
    return plan;
  }

  const cached = tokenPlanCache.get(key);
  if (cached !== undefined) {
    context?.plans.set(key, cached);
    return cached;
  }

  const plan = buildTokenPlan(queries);
  if (tokenPlanCache.size >= TOKEN_PLAN_CACHE_LIMIT) {
    tokenPlanCache.clear();
  }
  tokenPlanCache.set(key, plan);
  context?.plans.set(key, plan);

  return plan;
}

function buildTokenPlan(queries: readonly string[]): TokenPlan {
  const all = new Set<string>();
  const normalizedQueries: string[] = [];
  let hasTestIntent = false;

  for (const query of queries) {
    for (const token of tokenizeQuery(query)) {
      all.add(token);
    }

    if (!hasTestIntent && hasExplicitTestIntent(query)) {
      hasTestIntent = true;
    }

    // Only normalize reasonably sized queries for Markdown heading phrase check;
    // a multi-kilobyte stack trace will never match a short section heading.
    if (query.length <= MAX_CACHED_QUERY_LENGTH) {
      const normalized = normalizePhrase(query);
      if (normalized.length > 0) {
        normalizedQueries.push(normalized);
      }
    }
  }

  if (all.size === 0 && normalizedQueries.length === 0 && !hasTestIntent) {
    return EMPTY_PLAN;
  }

  const substring: string[] = [];
  for (const token of all) {
    if (token.length >= MIN_SUBSTRING_TOKEN_LENGTH && !STOP_WORDS.has(token)) {
      substring.push(token);
    }
  }

  // Keep the longest terms when a query is oversized: they are the ones that
  // actually discriminate between candidates.
  if (substring.length > MAX_SUBSTRING_TOKENS) {
    substring.sort((left, right) => right.length - left.length);
    substring.length = MAX_SUBSTRING_TOKENS;
  }

  return { all, substring, normalizedQueries, hasTestIntent };
}

const queryTokenCache = new Map<string, readonly string[]>();

/** Bounds the memo so a long-lived daemon cannot accumulate queries forever. */
const QUERY_TOKEN_CACHE_LIMIT = 512;

function tokenizeQuery(query: string): readonly string[] {
  if (query.length > MAX_CACHED_QUERY_LENGTH) {
    const tokens: string[] = [];
    for (const match of query.matchAll(IDENTIFIER_PATTERN)) {
      tokens.push(match[0].toLowerCase());
    }
    return tokens;
  }

  const cached = queryTokenCache.get(query);
  if (cached !== undefined) {
    return cached;
  }

  const tokens: string[] = [];
  for (const match of query.matchAll(IDENTIFIER_PATTERN)) {
    tokens.push(match[0].toLowerCase());
  }

  if (queryTokenCache.size >= QUERY_TOKEN_CACHE_LIMIT) {
    queryTokenCache.clear();
  }
  queryTokenCache.set(query, tokens);

  return tokens;
}

const loweredCache = new Map<string, string>();

/** Bounds the memo so a long-lived daemon cannot accumulate strings forever. */
const LOWERED_CACHE_LIMIT = 4096;

/**
 * Lowercases a metadata field, mapping null and empty to undefined.
 */
function lowered(value: string | null | undefined): string | undefined {
  // Metadata reaches this module straight from the index, so a field that a
  // future extractor leaves off must degrade to "no signal" rather than throw.
  if (typeof value !== "string" || value.length === 0) {
    return undefined;
  }

  if (value.length > MAX_CACHED_QUERY_LENGTH) {
    return value.toLowerCase();
  }

  const cached = loweredCache.get(value);
  if (cached !== undefined) {
    return cached;
  }

  const result = value.toLowerCase();
  if (loweredCache.size >= LOWERED_CACHE_LIMIT) {
    loweredCache.clear();
  }
  loweredCache.set(value, result);

  return result;
}

const testPathCache = new Map<string, boolean>();
const TEST_PATH_CACHE_LIMIT = 4096;

function isTestFilePath(filePath: string | null | undefined): boolean {
  if (typeof filePath !== "string" || filePath.length === 0) {
    return false;
  }

  if (filePath.length > MAX_CACHED_QUERY_LENGTH) {
    const normalized = filePath.includes("\\")
      ? filePath.replaceAll("\\", "/")
      : filePath;
    return (
      TEST_FILE_PATH_PATTERN.test(normalized) ||
      CAMELCASE_TEST_FILE_PATTERN.test(normalized)
    );
  }

  const cached = testPathCache.get(filePath);
  if (cached !== undefined) {
    return cached;
  }

  const normalized = filePath.includes("\\")
    ? filePath.replaceAll("\\", "/")
    : filePath;
  const result =
    TEST_FILE_PATH_PATTERN.test(normalized) ||
    CAMELCASE_TEST_FILE_PATTERN.test(normalized);

  if (testPathCache.size >= TEST_PATH_CACHE_LIMIT) {
    testPathCache.clear();
  }
  testPathCache.set(filePath, result);

  return result;
}

function normalizePhrase(value: string): string {
  return value
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, " ")
    .trim();
}

const wordSetCache = new Map<string, ReadonlySet<string>>();
const WORD_SET_CACHE_LIMIT = 4096;

function extractMarkdownWords(rawText: string): ReadonlySet<string> {
  const words = new Set<string>();
  for (const match of rawText.matchAll(IDENTIFIER_PATTERN)) {
    const token = match[0];
    words.add(token.toLowerCase());
    for (const part of token.matchAll(CAMEL_SPLIT_PATTERN)) {
      words.add(part[0].toLowerCase());
    }
  }
  return words;
}

function wordSet(rawText: string): ReadonlySet<string> {
  if (rawText.length > MAX_CACHED_QUERY_LENGTH) {
    return extractMarkdownWords(rawText);
  }

  const cached = wordSetCache.get(rawText);
  if (cached !== undefined) {
    return cached;
  }

  const words = extractMarkdownWords(rawText);
  if (wordSetCache.size >= WORD_SET_CACHE_LIMIT) {
    wordSetCache.clear();
  }
  wordSetCache.set(rawText, words);

  return words;
}

/**
 * Rewards Markdown sections whose query terms land on their heading or
 * breadcrumb scope, keeping docs competitive with code in mixed workspaces.
 */
function markdownPositionBoost(
  metadata: MarkdownEntityMetadata,
  plan: TokenPlan,
): number {
  const rawHeading =
    typeof metadata.heading === "string" && metadata.heading.length > 0
      ? metadata.heading
      : undefined;
  const rawScope =
    typeof metadata.scope === "string" && metadata.scope.length > 0
      ? metadata.scope
      : undefined;

  if (rawHeading !== undefined && plan.normalizedQueries.length > 0) {
    const normalizedHeading = normalizePhrase(rawHeading);
    if (normalizedHeading.length > 0) {
      const multiWord = normalizedHeading.includes(" ");
      for (const query of plan.normalizedQueries) {
        if (
          query === normalizedHeading ||
          (multiWord && ` ${query} `.includes(` ${normalizedHeading} `))
        ) {
          return NEUTRAL_WEIGHT + MARKDOWN_HEADING_EXACT_BOOST;
        }
      }
    }
  }

  const headingWords =
    rawHeading === undefined ? undefined : wordSet(rawHeading);
  const scopeWords = rawScope === undefined ? undefined : wordSet(rawScope);

  let strongestCategory = MATCH_NONE;
  let strongest = 0;
  let rest = 0;

  for (const token of plan.substring) {
    let category = MATCH_NONE;
    let boost = 0;

    if (headingWords?.has(token)) {
      category = MATCH_PARTIAL;
      boost = MARKDOWN_HEADING_TOKEN_BOOST;
    } else if (scopeWords?.has(token)) {
      category = MATCH_SCOPE;
      boost = MARKDOWN_SCOPE_TOKEN_BOOST;
    }

    if (category === MATCH_NONE) {
      continue;
    }

    if (category > strongestCategory) {
      rest += strongest;
      strongestCategory = category;
      strongest = boost;
    } else {
      rest += boost;
    }
  }

  if (strongestCategory === MATCH_NONE) {
    return NEUTRAL_WEIGHT;
  }

  const ceiling =
    strongestCategory === MATCH_SCOPE
      ? MARKDOWN_HEADING_TOKEN_BOOST * STRICTLY_BELOW
      : MARKDOWN_HEADING_EXACT_BOOST * 1.5;
  const total = strongest + rest * SECONDARY_MATCH_WEIGHT;

  return NEUTRAL_WEIGHT + Math.min(total, ceiling);
}

/**
 * Rewards code candidates whose query terms landed on a structurally meaningful
 * position (symbol name, enclosing scope, signature) over body-only matches.
 */
function codePositionBoost(
  metadata: Extract<EntityMetadata, { kind: "code" }>,
  plan: TokenPlan,
): number {
  const symbolName = lowered(metadata.symbolName);
  const scope = lowered(metadata.scope);
  const signature = lowered(metadata.signature);
  let strongestCategory = MATCH_NONE;
  let strongest = 0;
  let rest = 0;

  // An exact name match is the strongest signal available, and it is the only
  // one a stop word or a very short token can still earn.
  const exactToken =
    symbolName === undefined
      ? undefined
      : exactSymbolNameToken(symbolName, plan);
  if (exactToken !== undefined) {
    strongestCategory = MATCH_EXACT;
    strongest = SYMBOL_NAME_EXACT_BOOST;
  }

  for (const token of plan.substring) {
    // Already counted in full as the exact-name match. Skipping the token that
    // earned it — not just one equal to the whole name — is what keeps a
    // qualified name (`Foo::bar` matched by `bar`) from also collecting a
    // partial boost for the same token.
    if (token === exactToken) {
      continue;
    }

    const category = substringMatchCategory(
      token,
      symbolName,
      scope,
      signature,
    );
    if (category === MATCH_NONE) {
      continue;
    }

    const boost = MATCH_BOOSTS[category]!;
    if (category > strongestCategory) {
      rest += strongest;
      strongestCategory = category;
      strongest = boost;
    } else {
      rest += boost;
    }
  }

  if (strongestCategory === MATCH_NONE) {
    return NEUTRAL_WEIGHT;
  }

  const total = strongest + rest * SECONDARY_MATCH_WEIGHT;

  return NEUTRAL_WEIGHT + Math.min(total, BOOST_CEILINGS[strongestCategory]!);
}

/**
 * The query token that names this symbol outright, or undefined.
 *
 * Returns the token rather than a boolean so the caller can exclude it from
 * substring scanning; counting it twice inflated qualified names.
 */
function exactSymbolNameToken(
  symbolName: string,
  plan: TokenPlan,
): string | undefined {
  if (plan.all.has(symbolName)) {
    return symbolName;
  }

  const segments = identifierSegments(symbolName);
  if (segments.length > 1) {
    const last = segments[segments.length - 1]!;
    if (plan.all.has(last)) {
      return last;
    }
  }

  return undefined;
}

const segmentCache = new Map<string, readonly string[]>();

/** Bounds the memo so a long-lived daemon cannot accumulate names forever. */
const SEGMENT_CACHE_LIMIT = 4096;

function identifierSegments(value: string): readonly string[] {
  if (value.length > MAX_CACHED_QUERY_LENGTH) {
    return value.match(IDENTIFIER_PATTERN) ?? [];
  }

  const cached = segmentCache.get(value);
  if (cached !== undefined) {
    return cached;
  }

  const segments = value.match(IDENTIFIER_PATTERN) ?? [];
  if (segmentCache.size >= SEGMENT_CACHE_LIMIT) {
    segmentCache.clear();
  }
  segmentCache.set(value, segments);

  return segments;
}

/**
 * The strongest position a single substring-eligible token matched, or
 * MATCH_NONE.
 */
function substringMatchCategory(
  token: string,
  symbolName: string | undefined,
  scope: string | undefined,
  signature: string | undefined,
): number {
  if (symbolName !== undefined && isSubstringMatch(symbolName, token)) {
    return MATCH_PARTIAL;
  }

  if (scope !== undefined && isSubstringMatch(scope, token)) {
    return MATCH_SCOPE;
  }

  if (
    signature !== undefined &&
    !SIGNATURE_SYNTAX_STOP_WORDS.has(token) &&
    isSubstringMatch(signature, token)
  ) {
    return MATCH_SIGNATURE;
  }

  return MATCH_NONE;
}

/**
 * Strict forward containment only (`field.includes(token)`). Reverse
 * containment (`token.includes(field)`) is barred so common short symbol names
 * ("get", "set", "map", "log") do not match compound query words ("forget",
 * "dataset", "bitmap", "catalog").
 */
function isSubstringMatch(field: string, token: string): boolean {
  return field.includes(token);
}

function symbolTypeWeight(symbolType: CodeSymbolType): number {
  // Own-property lookup only. A plain object literal inherits from
  // Object.prototype, so an extractor emitting "constructor" or "toString"
  // would otherwise read a function off the prototype and turn the score into
  // NaN, destabilising sorting and voiding the pruning upper bound.
  if (!Object.hasOwn(SYMBOL_TYPE_WEIGHTS, symbolType)) {
    return NEUTRAL_WEIGHT;
  }

  const weight = SYMBOL_TYPE_WEIGHTS[symbolType];

  return Number.isFinite(weight) ? weight : NEUTRAL_WEIGHT;
}
