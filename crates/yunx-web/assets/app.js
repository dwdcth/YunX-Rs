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
})();
