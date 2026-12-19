# Search aggregation fixtures

These fixtures exercise the native Rust parsers in
`crates/witcode-tools/src/tool/handlers/web_search/parse.rs` for the eight
engines exposed by `WebSearchAggregate` / `SearchEngines`:
`baidu`, `bing`, `so` (360 Search), `sogou`, `github`, `google` (Google News
RSS), `yahoo`, `ddg` (DuckDuckGo HTML endpoint).

## Source and license

The parsing rules and result structures are modeled on the MIT-licensed
upstream project **ZCode-Search-Aggregation**:

- Repository: <https://github.com/zmcnet/ZCode-Search-Aggregation>
- License: MIT (`LICENSE` in that repository)
- Reference files: `mcp/engines.mjs` (engine request/parse rules)

The upstream repository does not ship static response fixtures, so these files
are hand-authored minimal reproductions of the page/RSS/JSON structures its
selectors target (2 per engine). They are not copied from upstream source
files; only observed markup conventions are reproduced. The Rust parsers are an
independent implementation, not a file-level port.

MIT license notice for the upstream reference:

```text
MIT License

Copyright (c) 2025 zmcnet

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Files

| Engine | Fixtures |
|---|---|
| baidu | `baidu/basic.html`, `baidu/content-right.html` |
| bing | `bing/basic.rss`, `bing/cdata.rss` |
| so | `so/basic.html`, `so/relative.html` |
| sogou | `sogou/basic.html`, `sogou/str-info.html` |
| github | `github/basic.json`, `github/no-description.json` |
| google | `google/news.rss`, `google/news-entities.rss` |
| yahoo | `yahoo/basic.html`, `yahoo/paragraph.html` |
| ddg | `ddg/basic.html`, `ddg/absolute.html` |

Fixtures are test data only and are never fetched at runtime.
