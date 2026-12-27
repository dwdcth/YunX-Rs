(function () {
  var saved = localStorage.getItem('yunx_theme') || 'light';
  document.documentElement.setAttribute('data-theme', saved);

  window.yunxToggleTheme = function () {
    var cur = document.documentElement.getAttribute('data-theme') || 'light';
    var next = cur === 'dark' ? 'light' : 'dark';
    document.documentElement.setAttribute('data-theme', next);
    localStorage.setItem('yunx_theme', next);
    return next;
  };

  window.yunxToast = function (text, kind) {
    var wrap = document.getElementById('yunx-toasts');
    if (!wrap) return;
    var el = document.createElement('div');
    var cls = 'alert shadow-md text-sm py-2 px-4 ';
    if (kind === 'success') cls += 'alert-success';
    else if (kind === 'warning') cls += 'alert-warning';
    else if (kind === 'error') cls += 'alert-error';
    else cls += 'alert-info';
    el.className = cls;
    el.textContent = text;
    wrap.appendChild(el);
    setTimeout(function () {
      el.style.opacity = '0';
      el.style.transition = 'opacity 220ms ease';
      setTimeout(function () { el.remove(); }, 260);
    }, 3600);
  };

  // Safe copy for both HTTPS and plain LAN HTTP (where navigator.clipboard is undefined).
  window.yunxCopy = function (text, label) {
    var done = function () {
      window.yunxToast((label || '内容') + '已复制到剪贴板', 'success');
    };
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(done).catch(function () { fallbackCopy(text, done); });
    } else {
      fallbackCopy(text, done);
    }
  };

  function fallbackCopy(text, cb) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.left = '-9999px';
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand('copy');
      cb();
    } catch (e) {
      window.yunxToast('复制失败，请手动选中复制', 'warning');
    }
    ta.remove();
  }

  function toastKindFromEvt(evt) {
    var hdr = evt && evt.detail && evt.detail.xhr && evt.detail.xhr.getResponseHeader('X-YunX-Toast');
    if (!hdr) return '';
    try {
      var data = JSON.parse(decodeURIComponent(hdr));
      return (data && data.kind) || '';
    } catch (_) {
      return '';
    }
  }

  // Close modal only when HTTP succeeded AND backend did not emit an error toast;
  // optionally reset the form so stale links/inputs do not linger next time.
  window.yunxCloseModalIfOk = function (dialogId, evt, formEl) {
    if (!evt || !evt.detail || !evt.detail.successful) return;
    if (toastKindFromEvt(evt) === 'error') return;
    if (formEl && typeof formEl.reset === 'function') formEl.reset();
    var dlg = document.getElementById(dialogId);
    if (dlg && typeof dlg.close === 'function') dlg.close();
  };

  window.yunxResetIfOk = function (formEl, evt) {
    if (!evt || !evt.detail || !evt.detail.successful) return;
    if (toastKindFromEvt(evt) === 'error') return;
    if (formEl && typeof formEl.reset === 'function') formEl.reset();
  };

  // Listen for HTMX responses carrying X-YunX-Toast header (URL-encoded JSON {"text":..., "kind":...})
  document.addEventListener('htmx:afterRequest', function (evt) {
    var hdr = evt.detail.xhr && evt.detail.xhr.getResponseHeader('X-YunX-Toast');
    if (!hdr) return;
    try {
      var data = JSON.parse(decodeURIComponent(hdr));
      if (data && data.text) window.yunxToast(data.text, data.kind || 'info');
    } catch (_) {
      window.yunxToast(decodeURIComponent(hdr), 'info');
    }
  });

  // Shared natural sort matching yunx_core::cloud::natural_cmp (overflow-free ASCII digit runs)
  function isAsciiDigit(ch) {
    var code = ch.charCodeAt(0);
    return code >= 48 && code <= 57;
  }
  window.yunxNaturalCmp = function (a, b) {
    a = String(a || '');
    b = String(b || '');
    var i = 0, j = 0;
    var al = a.length, bl = b.length;
    var zeroTie = 0;
    while (i < al && j < bl) {
      if (isAsciiDigit(a[i]) && isAsciiDigit(b[j])) {
        var ai = i;
        while (ai < al && isAsciiDigit(a[ai])) ai++;
        var bj = j;
        while (bj < bl && isAsciiDigit(b[bj])) bj++;
        var as = i;
        while (as < ai && a[as] === '0') as++;
        var bs = j;
        while (bs < bj && b[bs] === '0') bs++;
        var aSigLen = ai - as;
        var bSigLen = bj - bs;
        if (aSigLen !== bSigLen) return aSigLen < bSigLen ? -1 : 1;
        for (var k = 0; k < aSigLen; k++) {
          var ca = a.charCodeAt(as + k);
          var cb = b.charCodeAt(bs + k);
          if (ca !== cb) return ca < cb ? -1 : 1;
        }
        if (zeroTie === 0 && (ai - i) !== (bj - j)) {
          zeroTie = (ai - i) < (bj - j) ? -1 : 1;
        }
        i = ai;
        j = bj;
      } else {
        var ap = a.codePointAt(i);
        var bp = b.codePointAt(j);
        var ac = String.fromCodePoint(ap);
        var bc = String.fromCodePoint(bp);
        var acl = ac.toLowerCase();
        var bcl = bc.toLowerCase();
        if (acl !== bcl) return acl < bcl ? -1 : 1;
        i += ac.length;
        j += bc.length;
      }
    }
    if (i !== al || j !== bl) return (al - i) < (bl - j) ? -1 : 1;
    if (zeroTie !== 0) return zeroTie;
    return a === b ? 0 : (a < b ? -1 : 1);
  };

  function loadSortState(storageKey) {
    try {
      var raw = sessionStorage.getItem(storageKey);
      if (raw) {
        var s = JSON.parse(raw);
        if (s && (s.col === 'name' || s.col === 'size' || s.col === 'mtime') && (s.dir === 'asc' || s.dir === 'desc')) {
          return s;
        }
      }
    } catch (_) {}
    return { col: 'name', dir: 'asc' };
  }
  function saveSortState(storageKey, s) {
    try { sessionStorage.setItem(storageKey, JSON.stringify(s)); } catch (_) {}
  }

  // Reusable client-side table sorter (folders pinned first, natural name order, empty mtime last)
  window.yunxSortTable = function (opts) {
    var tbody = document.getElementById(opts.tbodyId);
    if (!tbody) return;
    var st = loadSortState(opts.storageKey);
    if (opts.toggleCol) {
      if (st.col === opts.toggleCol) {
        st.dir = st.dir === 'asc' ? 'desc' : 'asc';
      } else {
        st.col = opts.toggleCol;
        st.dir = opts.toggleCol === 'name' ? 'asc' : 'desc';
      }
      saveSortState(opts.storageKey, st);
    }
    var rows = Array.prototype.slice.call(tbody.querySelectorAll('tr'));
    var mul = st.dir === 'desc' ? -1 : 1;
    rows.sort(function (ra, rb) {
      var ad = ra.dataset.isdir === '1';
      var bd = rb.dataset.isdir === '1';
      if (ad !== bd) return ad ? -1 : 1;
      var an = ra.dataset.name || '';
      var bn = rb.dataset.name || '';
      if (st.col === 'size') {
        if (ad) return window.yunxNaturalCmp(an, bn);
        var asz = parseInt(ra.dataset.size || '0', 10) || 0;
        var bsz = parseInt(rb.dataset.size || '0', 10) || 0;
        if (asz !== bsz) return (asz < bsz ? -1 : 1) * mul;
        return window.yunxNaturalCmp(an, bn);
      }
      if (st.col === 'mtime') {
        var am = ra.dataset.mtime || '';
        var bm = rb.dataset.mtime || '';
        if (!am && !bm) return window.yunxNaturalCmp(an, bn);
        if (!am) return 1;
        if (!bm) return -1;
        if (am !== bm) return (am < bm ? -1 : 1) * mul;
        return window.yunxNaturalCmp(an, bn);
      }
      return window.yunxNaturalCmp(an, bn) * mul;
    });
    var frag = document.createDocumentFragment();
    for (var idx = 0; idx < rows.length; idx++) frag.appendChild(rows[idx]);
    tbody.appendChild(frag);

    var ths = document.querySelectorAll(opts.thScopeSelector + ' [data-sort-th]');
    for (var t = 0; t < ths.length; t++) {
      var col = ths[t].getAttribute('data-sort-th');
      var active = col === st.col;
      ths[t].setAttribute('aria-sort', active ? (st.dir === 'asc' ? 'ascending' : 'descending') : 'none');
      var btn = ths[t].querySelector('.yunx-sort-btn');
      if (btn) btn.classList.toggle('active', active);
      var arrow = ths[t].querySelector('.yunx-sort-arrow');
      if (arrow) arrow.textContent = active ? (st.dir === 'asc' ? '↑' : '↓') : '';
    }
  };

  // Paste from clipboard into target input/textarea, gracefully degrading on plain LAN HTTP
  window.yunxPasteInto = function (selector, autoSubmit) {
    var el = document.querySelector(selector);
    if (!el) return;
    if (!navigator.clipboard || !window.isSecureContext || typeof navigator.clipboard.readText !== 'function') {
      window.yunxToast('当前 HTTP 环境浏览器禁止脚本读取剪贴板，请直接 Ctrl+V 粘贴', 'warning');
      el.focus();
      return;
    }
    navigator.clipboard.readText().then(function (text) {
      var val = (text || '').trim();
      if (!val) {
        window.yunxToast('剪贴板为空', 'warning');
        return;
      }
      el.value = val;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.focus();
      if (autoSubmit && el.form) {
        if (typeof el.form.requestSubmit === 'function') el.form.requestSubmit();
        else el.form.submit();
      }
    }).catch(function () {
      window.yunxToast('读取剪贴板被浏览器拦截，请直接 Ctrl+V 粘贴', 'warning');
      el.focus();
    });
  };

  // Global keyboard shortcuts: Ctrl/Cmd+Enter submits textarea form; '/' focuses quick search
  document.addEventListener('keydown', function (e) {
    var t = e.target;
    var tag = t && t.tagName ? t.tagName.toUpperCase() : '';
    if ((e.ctrlKey || e.metaKey) && e.key === 'Enter' && tag === 'TEXTAREA' && t.form) {
      e.preventDefault();
      if (typeof t.form.requestSubmit === 'function') t.form.requestSubmit();
      else t.form.submit();
      return;
    }
    if (e.key === '/' && !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey) {
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (t && t.isContentEditable)) return;
      if (document.querySelector('dialog[open]')) return;
      var candidates = document.querySelectorAll('[data-quick-search]');
      for (var i = candidates.length - 1; i >= 0; i--) {
        if (candidates[i].offsetParent !== null) {
          e.preventDefault();
          candidates[i].focus();
          break;
        }
      }
    }
  });
})();
