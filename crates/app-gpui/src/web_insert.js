function insertHisyocodeText(text, dropX, dropY) {
  try {
    var EDITABLE = 'textarea, input, [contenteditable]';
    var INPUT_TYPES = { text: 1, search: 1, url: 1, email: 1, tel: 1, '': 1 };

    function parentOf(el) {
      if (!el) return null;
      if (el.parentElement) return el.parentElement;
      if (el.parentNode && el.parentNode.host) return el.parentNode.host;
      if (el.getRootNode) {
        var root = el.getRootNode();
        if (root && root.host) return root.host;
      }
      return null;
    }

    function isEditable(el) {
      if (!el || el.nodeType !== 1) return false;
      var tag = (el.tagName || '').toLowerCase();
      if (el.disabled || el.readOnly || el.matches(':disabled')) return false;
      if (el.getAttribute && el.getAttribute('aria-disabled') === 'true') return false;
      if (el.closest && el.closest('[inert]')) return false;
      if (tag === 'textarea') return true;
      if (tag === 'input') {
        var t = (el.type || 'text').toLowerCase();
        return !!INPUT_TYPES[t];
      }
      var ce = el.getAttribute ? el.getAttribute('contenteditable') : null;
      return el.isContentEditable && (ce === '' || ce === 'true' || ce === 'plaintext-only');
    }

    function isVisible(el) {
      if (!el || !el.getBoundingClientRect) return false;
      var r = el.getBoundingClientRect();
      if (r.width < 12 || r.height < 12) return false;
      var doc = el.ownerDocument || document;
      var win = doc.defaultView || window;
      var st = win.getComputedStyle ? win.getComputedStyle(el) : null;
      if (st && (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0')) return false;
      return true;
    }

    function deepActiveElement(doc) {
      var cur = doc.activeElement;
      var depth = 0;
      while (cur && depth++ < 12) {
        if (cur.shadowRoot && cur.shadowRoot.activeElement) {
          cur = cur.shadowRoot.activeElement;
          continue;
        }
        if (cur.tagName === 'IFRAME') {
          try {
            if (cur.contentDocument && cur.contentDocument.activeElement) {
              cur = cur.contentDocument.activeElement;
              continue;
            }
          } catch (_) {}
        }
        break;
      }
      return cur;
    }

    function deepElementFromPoint(doc, x, y) {
      var root = doc;
      var cx = x;
      var cy = y;
      var cur = null;
      for (var i = 0; i < 12; i++) {
        if (!root || !root.elementFromPoint) break;
        var hit = root.elementFromPoint(cx, cy);
        if (!hit || hit === cur) break;
        cur = hit;
        if (hit.tagName === 'IFRAME') {
          try {
            var idoc = hit.contentDocument;
            if (idoc) {
              var ir = hit.getBoundingClientRect();
              cx -= ir.left + hit.clientLeft;
              cy -= ir.top + hit.clientTop;
              root = idoc;
              continue;
            }
          } catch (_) {}
        }
        if (hit.shadowRoot && hit.shadowRoot.elementFromPoint) {
          var inner = hit.shadowRoot.elementFromPoint(cx, cy);
          if (inner && inner !== hit) {
            root = hit.shadowRoot;
            continue;
          }
        }
        break;
      }
      return cur;
    }

    function collectEditables(root, out, seen, state, depth) {
      if (!root || depth > 8 || state.left <= 0) return;
      try {
        var found = root.querySelectorAll(EDITABLE);
        for (var i = 0; i < found.length && state.left > 0; i++) {
          state.left--;
          var el = found[i];
          if (seen.indexOf(el) === -1 && isEditable(el) && isVisible(el)) {
            seen.push(el);
            out.push(el);
          }
        }
        var all = root.querySelectorAll('*');
        for (var j = 0; j < all.length && state.left > 0; j++) {
          state.left--;
          var node = all[j];
          if (node.shadowRoot) {
            collectEditables(node.shadowRoot, out, seen, state, depth + 1);
          }
          if (node.tagName === 'IFRAME') {
            try {
              if (node.contentDocument) {
                collectEditables(node.contentDocument, out, seen, state, depth + 1);
              }
            } catch (_) {}
          }
        }
      } catch (_) {}
    }

    function scoreEditable(el) {
      var tag = (el.tagName || '').toLowerCase();
      var r = el.getBoundingClientRect();
      var doc = el.ownerDocument || document;
      var win = doc.defaultView || window;
      var vh = win.innerHeight || 800;
      var score = 0;
      var ce = el.getAttribute ? el.getAttribute('contenteditable') : null;
      if (tag === 'textarea') score += 45;
      else if (el.isContentEditable || ce === '' || ce === 'true' || ce === 'plaintext-only') score += 42;
      else score += 15;

      if (el.hasAttribute && el.hasAttribute('data-lexical-editor')) score += 25;
      if (el.className && String(el.className).indexOf('ProseMirror') !== -1) score += 25;
      if (el.autofocus) score += 15;
      score += Math.min(30, (r.width * r.height) / 1500);
      score += ((r.top + r.height / 2) / Math.max(1, vh)) * 25;

      var hint = (
        (el.getAttribute && el.getAttribute('placeholder') || '') + ' ' +
        (el.getAttribute && el.getAttribute('aria-label') || '') + ' ' +
        (el.name || '')
      ).toLowerCase();
      var type = tag === 'input' ? (el.type || 'text').toLowerCase() : '';
      var role = el.getAttribute ? (el.getAttribute('role') || '').toLowerCase() : '';
      if (type === 'search' || role === 'searchbox' || /search|検索|filter/.test(hint)) {
        score -= 120;
      }
      if (r.width < 60) score -= 30;
      return score;
    }

    function pickBest(list) {
      var best = null;
      var bestScore = -1e9;
      for (var i = 0; i < list.length; i++) {
        var s = scoreEditable(list[i]);
        if (s > bestScore) {
          bestScore = s;
          best = list[i];
        }
      }
      return best;
    }

    function findFromDropPoint(x, y) {
      if (typeof x !== 'number' || typeof y !== 'number') return null;
      var hit = deepElementFromPoint(document, x, y);
      var cur = hit;
      for (; cur; cur = parentOf(cur)) {
        if (isEditable(cur) && isVisible(cur)) return cur;
      }
      cur = hit;
      for (var step = 0; step < 5 && cur; step++) {
        var tag = (cur.tagName || '').toUpperCase();
        if (tag !== 'BODY' && tag !== 'HTML' && cur.getBoundingClientRect) {
          var rect = cur.getBoundingClientRect();
          if (rect.height > 0 && rect.height <= 280) {
            var nested = [];
            collectEditables(cur, nested, [], { left: 1000 }, 0);
            if (nested.length > 0) return pickBest(nested);
          }
        }
        cur = parentOf(cur);
      }
      return null;
    }

    var active = deepActiveElement(document);
    var target = findFromDropPoint(dropX, dropY);
    if (!target && active && isEditable(active) && isVisible(active)) {
      target = active;
    }
    if (!target) {
      var all = [];
      collectEditables(document, all, [], { left: 5000 }, 0);
      target = pickBest(all);
    }
    if (!target) return 'none';

    var hadFocus = (active === target);
    var doc = target.ownerDocument || document;
    var win = doc.defaultView || window;
    target.focus({ preventScroll: false });

    function inputEvent(type, chunk, cancelable) {
      return new win.InputEvent(type, {
        bubbles: true, composed: true, cancelable: cancelable, inputType: 'insertText', data: chunk
      });
    }

    var tag = (target.tagName || '').toLowerCase();
    if (tag === 'textarea' || tag === 'input') {
      var val = target.value || '';
      var start = val.length;
      var end = val.length;
      if (hadFocus && typeof target.selectionStart === 'number') {
        start = target.selectionStart;
        end = typeof target.selectionEnd === 'number' ? target.selectionEnd : start;
      }
      var before = val.slice(0, start);
      var after = val.slice(end);
      var prefix = (before.length > 0 && !/\s$/.test(before)) ? ' ' : '';
      var suffix = (after.length > 0 && !/^\s/.test(after)) ? ' ' : '';
      var chunk = prefix + text + suffix;
      var next = before + chunk + after;

      var proto = tag === 'textarea'
        ? (win.HTMLTextAreaElement && win.HTMLTextAreaElement.prototype)
        : (win.HTMLInputElement && win.HTMLInputElement.prototype);
      var desc = proto ? Object.getOwnPropertyDescriptor(proto, 'value') : null;
      if (!target.dispatchEvent(inputEvent('beforeinput', chunk, true))) return 'error';
      if (desc && desc.set) desc.set.call(target, next);
      else target.value = next;

      var caret = start + chunk.length;
      if (target.selectionStart !== null) target.setSelectionRange(caret, caret);
      target.dispatchEvent(inputEvent('input', chunk, false));
      target.dispatchEvent(new win.Event('change', { bubbles: true }));
      return target.value === next ? 'ok' : 'error';
    }

    var root = target.getRootNode();
    var sel = (root.getSelection && root.getSelection()) || win.getSelection();
    if (!sel) return 'error';
    var range = sel.rangeCount > 0 ? sel.getRangeAt(0) : null;
    if (!hadFocus || !range || !target.contains(range.startContainer) || !target.contains(range.endContainer)) {
      range = doc.createRange();
      range.selectNodeContents(target);
      range.collapse(false);
      sel.removeAllRanges();
      sel.addRange(range);
    }
    var pre = doc.createRange();
    pre.selectNodeContents(target);
    pre.setEnd(range.startContainer, range.startOffset);
    var post = doc.createRange();
    post.selectNodeContents(target);
    post.setStart(range.endContainer, range.endOffset);
    var before = pre.toString();
    var after = post.toString();
    var prefix = (before.length > 0 && !/\s$/.test(before)) ? ' ' : '';
    var suffix = (after.length > 0 && !/^\s/.test(after)) ? ' ' : '';
    var chunk = prefix + text + suffix;
    var expected = before + chunk + after;
    var original = target.textContent;
    if (doc.execCommand('insertText', false, chunk) || target.textContent !== original) {
      return target.textContent === expected ? 'ok' : 'error';
    }

    // A canceled beforeinput belongs to the editor. Confirm its change before reporting success.
    var allowed = target.dispatchEvent(inputEvent('beforeinput', chunk, true));
    if (!allowed || target.textContent !== original) {
      return target.textContent === expected ? 'ok' : 'error';
    }
    range.deleteContents();
    var node = doc.createTextNode(chunk);
    range.insertNode(node);
    range.setStartAfter(node);
    range.collapse(true);
    sel.removeAllRanges();
    sel.addRange(range);
    target.dispatchEvent(inputEvent('input', chunk, false));
    return target.textContent === expected ? 'ok' : 'error';
  } catch (_) {
    return 'error';
  }
}
