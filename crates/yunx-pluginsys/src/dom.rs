use std::collections::HashMap;

use scraper::{Html, Selector};

/// Snapshot of a parsed HTML document held as integer handles for the JS sandbox.
#[derive(Default)]
pub struct DomStore {
    next_id: i32,
    docs: HashMap<i32, Html>,
    /// Element nodes are stored as `(doc_id, outer_html, inner_html, text, tag, attrs)`.
    elems: HashMap<i32, ElemData>,
}

#[derive(Clone)]
struct ElemData {
    doc_id: i32,
    tag: String,
    text: String,
    inner_html: String,
    outer_html: String,
    attrs: HashMap<String, String>,
    is_doc: bool,
}

impl DomStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse(&mut self, html_text: &str) -> i32 {
        let doc = Html::parse_document(html_text);
        self.next_id += 1;
        let doc_id = self.next_id;
        let title = Selector::parse("title")
            .ok()
            .and_then(|sel| doc.select(&sel).next())
            .map(|el| el.text().collect::<String>())
            .unwrap_or_default();
        let mut attrs = HashMap::new();
        attrs.insert("__title".to_string(), title);
        let root_text = doc.root_element().text().collect::<String>();
        let root_inner = doc.root_element().inner_html();
        let root_outer = doc.root_element().html();
        self.elems.insert(
            doc_id,
            ElemData {
                doc_id,
                tag: "document".to_string(),
                text: root_text,
                inner_html: root_inner,
                outer_html: root_outer,
                attrs,
                is_doc: true,
            },
        );
        self.docs.insert(doc_id, doc);
        doc_id
    }

    pub fn query(&mut self, scope_id: i32, selector: &str) -> Vec<i32> {
        let Ok(sel) = Selector::parse(selector) else {
            return Vec::new();
        };
        let Some(scope) = self.elems.get(&scope_id).cloned() else {
            return Vec::new();
        };
        let matched: Vec<ElemData> = if scope.is_doc {
            let Some(doc) = self.docs.get(&scope.doc_id) else {
                return Vec::new();
            };
            doc.select(&sel)
                .map(|el| {
                    let attrs = el
                        .value()
                        .attrs()
                        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                        .collect();
                    ElemData {
                        doc_id: scope.doc_id,
                        tag: el.value().name().to_string(),
                        text: el.text().collect::<String>(),
                        inner_html: el.inner_html(),
                        outer_html: el.html(),
                        attrs,
                        is_doc: false,
                    }
                })
                .collect()
        } else {
            let fragment = Html::parse_fragment(&scope.inner_html);
            fragment
                .select(&sel)
                .map(|el| {
                    let attrs = el
                        .value()
                        .attrs()
                        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                        .collect();
                    ElemData {
                        doc_id: scope.doc_id,
                        tag: el.value().name().to_string(),
                        text: el.text().collect::<String>(),
                        inner_html: el.inner_html(),
                        outer_html: el.html(),
                        attrs,
                        is_doc: false,
                    }
                })
                .collect()
        };

        let mut ids = Vec::with_capacity(matched.len());
        for data in matched {
            self.next_id += 1;
            let id = self.next_id;
            self.elems.insert(id, data);
            ids.push(id);
        }
        ids
    }

    pub fn text(&self, id: i32) -> Option<String> {
        self.elems.get(&id).map(|e| e.text.clone())
    }

    pub fn html(&self, id: i32) -> Option<String> {
        self.elems.get(&id).map(|e| e.inner_html.clone())
    }

    pub fn outer_html(&self, id: i32) -> Option<String> {
        self.elems.get(&id).map(|e| e.outer_html.clone())
    }

    pub fn attr(&self, id: i32, name: &str) -> Option<String> {
        self.elems
            .get(&id)
            .and_then(|e| e.attrs.get(&name.to_ascii_lowercase()).cloned())
    }

    pub fn tag(&self, id: i32) -> Option<String> {
        self.elems.get(&id).map(|e| e.tag.clone())
    }

    pub fn title(&self, id: i32) -> String {
        let Some(e) = self.elems.get(&id) else {
            return String::new();
        };
        let doc_id = e.doc_id;
        self.elems
            .get(&doc_id)
            .and_then(|d| d.attrs.get("__title").cloned())
            .unwrap_or_default()
    }
}

pub const DOM_PRELUDE_JS: &str = r#"
function __yunx_Element(h) { this.__h = h; }
Object.defineProperties(__yunx_Element.prototype, {
  text:        { get: function () { return __dom_text(this.__h); } },
  textContent: { get: function () { return __dom_text(this.__h); } },
  innerHTML:   { get: function () { return __dom_html(this.__h); } },
  tag:         { get: function () { return __dom_tag(this.__h); } },
  tagName:     { get: function () { var t = __dom_tag(this.__h); return t ? String(t).toUpperCase() : t; } },
  id:          { get: function () { var v = __dom_attr(this.__h, 'id'); return v === null ? '' : v; } }
});
__yunx_Element.prototype.html = function () { return __dom_html(this.__h); };
__yunx_Element.prototype.attr = function (name) { return __dom_attr(this.__h, String(name)); };
__yunx_Element.prototype.getAttribute = function (name) { return __dom_attr(this.__h, String(name)); };
__yunx_Element.prototype.querySelector = function (sel) {
  var ids = __dom_query(this.__h, String(sel));
  return ids.length > 0 ? new __yunx_Element(ids[0]) : null;
};
__yunx_Element.prototype.querySelectorAll = function (sel) {
  return __dom_query(this.__h, String(sel)).map(function (id) { return new __yunx_Element(id); });
};

function __yunx_Document(h) { this.__h = h; }
__yunx_Document.prototype = Object.create(__yunx_Element.prototype);
__yunx_Document.prototype.constructor = __yunx_Document;
Object.defineProperties(__yunx_Document.prototype, {
  title: { get: function () { return __dom_title(this.__h); } },
  body:  { get: function () { return this.querySelector('body') || new __yunx_Element(this.__h); } }
});
__yunx_Document.prototype.getElementById = function (id) {
  id = String(id);
  if (!/^[A-Za-z0-9_-]+$/.test(id)) return null;
  return this.querySelector('#' + id);
};

function yunx_dom(html) { return new __yunx_Document(__dom_parse(String(html))); }

var document = yunx_dom('<!DOCTYPE html><html><head><title></title></head><body></body></html>');

function yunx_fetch(url) {
  var raw = __yunx_fetch_raw(String(url));
  var res;
  try { res = JSON.parse(raw); } catch (e) { return { status: 0, headers: {}, body: '', error: String(e) }; }
  if (res && res.status >= 200 && res.status < 300 && res.body) {
    document = yunx_dom(res.body);
  }
  return res;
}

function yunx_log() {
  var parts = [];
  for (var i = 0; i < arguments.length; i++) parts.push(String(arguments[i]));
  __yunx_log_raw(parts.join(' '));
}

var console = {
  log: yunx_log,
  info: yunx_log,
  warn: yunx_log,
  error: yunx_log
};

var GM_log = yunx_log;
function GM_xmlhttpRequest(opts) {
  if (!opts || !opts.url) return;
  var res = yunx_fetch(opts.url);
  if (res && res.status >= 200 && res.status < 400) {
    if (typeof opts.onload === 'function') {
      opts.onload({ status: res.status, responseText: res.body, responseHeaders: '' });
    }
  } else if (typeof opts.onerror === 'function') {
    opts.onerror(res);
  }
}
"#;
