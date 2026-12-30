// The rich editor's page script (OUTLOOK_PARITY.md C-01), injected by
// `compose::build_rich_editor` into every composer, signature and template
// editor, in its own script world. `rich_editor.rs` calls the functions of
// `lookoutEditor` below; the page reports the formatting at the cursor back
// through the `lookoutEditor` message handler.
//
// Formatting goes through `document.execCommand` wherever WebKit has a
// command for it, because that is what keeps Undo working.

(function () {
    'use strict';
    if (window.lookoutEditor) return;

    // What `<font size="1".."7">` means, in points and in WebKit's pixels.
    var FONT_SIZE_PT = [0, 8, 10, 12, 14, 18, 24, 36];
    var FONT_SIZE_PX = [0, 10, 13, 16, 18, 24, 32, 48];
    var QUOTE_STYLE = 'margin: 4px 0 4px 16px; padding-left: 8px; border-left: 2px solid #999;';
    var CASE_MARKER = '--lookout-case';
    var BLOCKS = 'p,div,h1,h2,h3,h4,h5,h6,pre,li,td,th,blockquote';

    // --- Selection -----------------------------------------------------------

    /// Puts the caret back in the page when it has none: a command from the
    /// toolbar must land in the text even if it was never clicked into.
    function ensureSelection() {
        document.body.focus();
        var selection = window.getSelection();
        if (selection.rangeCount && document.body.contains(selection.getRangeAt(0).commonAncestorContainer)) return selection;
        var range = document.createRange();
        range.selectNodeContents(document.body);
        range.collapse(false);
        selection.removeAllRanges();
        selection.addRange(range);
        return selection;
    }

    function elementOf(node) {
        return node && node.nodeType !== Node.ELEMENT_NODE ? node.parentElement : node;
    }

    /// The element whose formatting stands for the selection: the one around
    /// its first selected character.
    function focusElement() {
        var selection = window.getSelection();
        if (!selection.rangeCount) return document.body;
        var range = selection.getRangeAt(0);
        var node = range.startContainer;
        if (!range.collapsed) {
            var text = selectedTextNodes(range)[0];
            if (text) node = text;
        } else if (node.nodeType === Node.ELEMENT_NODE && node.childNodes[range.startOffset]) {
            node = node.childNodes[range.startOffset];
        }
        var element = elementOf(node);
        return element && document.body.contains(element) ? element : document.body;
    }

    /// The text nodes with at least one selected character, in order.
    function selectedTextNodes(range) {
        var root = range.commonAncestorContainer;
        if (root.nodeType === Node.TEXT_NODE) return range.collapsed ? [] : [root];
        var walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
        var found = [];
        while (walker.nextNode()) {
            var node = walker.currentNode;
            if (!range.intersectsNode(node) || !node.length) continue;
            if (node === range.endContainer && range.endOffset === 0) continue;
            if (node === range.startContainer && range.startOffset === node.length) continue;
            found.push(node);
        }
        return found;
    }

    /// The innermost block elements the selection touches.
    function selectedBlocks() {
        var range = ensureSelection().getRangeAt(0);
        var nodes = range.collapsed ? [focusElement()] : selectedTextNodes(range);
        var blocks = [];
        nodes.forEach(function (node) {
            var block = elementOf(node).closest(BLOCKS);
            if (block && block !== document.body && document.body.contains(block) && blocks.indexOf(block) < 0) blocks.push(block);
        });
        return blocks;
    }

    // --- Commands ------------------------------------------------------------

    /// `css`: write the result as a `style`, not an obsolete tag.
    function exec(command, value, css) {
        document.execCommand('styleWithCSS', false, css ? 'true' : 'false');
        document.execCommand(command, false, value === undefined ? null : value);
    }

    function command(name, value, css) {
        ensureSelection();
        exec(name, value, css);
        reportAgain();
    }

    // A size chosen with nothing selected, waiting for the next typed text.
    var pendingSize = null;
    // The real size of each `<font>` made by `fontSize`, since Redo puts
    // WebKit's own `size` attribute back.
    var fontPoints = new WeakMap();

    /// Rewrites `size` attributes into styles, so the only `<font size>` in
    /// the page is ever the one `fontSize` just made.
    function normaliseFontSizes(root) {
        root.querySelectorAll('font[size]').forEach(function (font) {
            var attribute = font.getAttribute('size');
            var size = parseInt(attribute, 10);
            if (/^\s*[+-]/.test(attribute)) size += 3;
            if (fontPoints.has(font)) font.style.fontSize = fontPoints.get(font) + 'pt';
            else if (!font.style.fontSize && size) font.style.fontSize = FONT_SIZE_PT[Math.min(7, Math.max(1, size))] + 'pt';
            font.removeAttribute('size');
        });
    }

    function convertMarkers(marker, pt) {
        var found = document.querySelectorAll('font[size="' + marker + '"]');
        found.forEach(function (font) {
            fontPoints.set(font, pt);
            font.style.fontSize = pt + 'pt';
            font.removeAttribute('size');
        });
        return found.length > 0;
    }

    /// WebKit only knows the sizes 1 to 7. One of them marks the text, and
    /// the elements it makes then get the real size; they are WebKit's own
    /// elements, so Undo still removes them.
    function fontSize(pt) {
        var selection = ensureSelection();
        var range = selection.getRangeAt(0);
        normaliseFontSizes(document.body);
        // Text that already has the marker's size would be left unmarked.
        var used = selectedTextNodes(range).concat(range.collapsed ? [focusElement()] : []).map(function (node) {
            return Math.round(parseFloat(getComputedStyle(elementOf(node)).fontSize));
        });
        var marker = 7;
        while (marker > 1 && used.indexOf(FONT_SIZE_PX[marker]) >= 0) marker--;
        exec('fontSize', marker, false);
        convertMarkers(marker, pt);
        pendingSize = selection.isCollapsed ? { pt: pt, marker: marker } : null;
        reportAgain();
    }

    // Edits WebKit has no command for (line spacing, direction, change of
    // case). An alignment command makes WebKit record the blocks' old
    // `style` for Undo; the style it wrote is then replaced by the wanted
    // one. Redo would write the alignment again, so what it should be, and
    // any text changed with it, is kept here.
    var directEdits = [];
    var probing = false;
    var caseEdits = 0;

    function editBlocks(name, value) {
        ensureSelection();
        var before = new Map();
        document.querySelectorAll(BLOCKS).forEach(function (block) {
            before.set(block, block.getAttribute('style'));
        });
        var used = selectedBlocks().map(function (block) { return getComputedStyle(block).textAlign; });
        var probe = [['justify', 'justifyFull'], ['right', 'justifyRight'], ['center', 'justifyCenter'], ['left', 'justifyLeft']].find(function (entry) {
            return used.indexOf(entry[0]) < 0;
        });
        if (!probe) return [];
        var edits = [];
        // The listeners must not take the alignment for an edit of its own.
        probing = true;
        exec(probe[1]);
        probing = false;
        directEdits = directEdits.filter(function (edit) { return !edit.undone; });
        document.querySelectorAll(BLOCKS).forEach(function (block) {
            var written = block.getAttribute('style');
            var old = before.has(block) ? before.get(block) : null;
            if (written === old) return;
            if (old === null) block.removeAttribute('style');
            else block.setAttribute('style', old);
            block.style.setProperty(name, value);
            edits.push({ block: block, old: old, written: written, wanted: block.getAttribute('style'), texts: [], undone: false });
        });
        directEdits = directEdits.concat(edits);
        return edits;
    }

    function blockStyle(name, value) {
        editBlocks(name, value);
        reportAgain();
    }

    function replayDirectEdits(undo) {
        for (var i = 0; i < directEdits.length; i++) {
            // Undo walks back from the newest edit, Redo forward from the oldest.
            var edit = directEdits[undo ? directEdits.length - 1 - i : i];
            var style = edit.block.getAttribute('style');
            if (undo && !edit.undone && (style || null) === (edit.old || null)) {
                edit.undone = true;
                swapTexts(edit, 'text', 'old');
            } else if (!undo && edit.undone && style === edit.written) {
                edit.block.setAttribute('style', edit.wanted);
                edit.undone = false;
                swapTexts(edit, 'old', 'text');
            }
        }
    }

    function swapTexts(edit, from, to) {
        edit.texts.forEach(function (run) {
            if (run.node.data.substr(run.start, run[from].length) === run[from]) run.node.replaceData(run.start, run[from].length, run[to]);
        });
    }

    /// A quote is an indented block with a rule down its side, styled inline
    /// so the recipient sees it as well.
    function toggleQuote() {
        ensureSelection();
        if (enclosingQuote(focusElement())) {
            exec('outdent');
        } else {
            var before = Array.from(document.querySelectorAll('blockquote'));
            exec('indent');
            document.querySelectorAll('blockquote').forEach(function (quote) {
                if (before.indexOf(quote) < 0) quote.setAttribute('style', QUOTE_STYLE);
            });
        }
        reportAgain();
    }

    /// The quote around `element`; WebKit's plain indents are blockquotes too.
    function enclosingQuote(element) {
        for (var quote = element.closest('blockquote'); quote; quote = quote.parentElement && quote.parentElement.closest('blockquote')) {
            if (quote.style.borderStyle !== 'none') return quote;
        }
        return null;
    }

    function changeCase(mode) {
        var range = ensureSelection().getRangeAt(0);
        if (range.collapsed) return;
        var runs = selectedTextNodes(range).map(function (node) {
            return {
                node: node,
                start: node === range.startContainer ? range.startOffset : 0,
                end: node === range.endContainer ? range.endOffset : node.length,
            };
        });
        var sentenceStart = true;
        var wordStart = true;
        var lastBlock = null;
        runs.forEach(function (run) {
            // A new paragraph starts a new sentence.
            var block = elementOf(run.node).closest(BLOCKS);
            if (block !== lastBlock) sentenceStart = wordStart = true;
            lastBlock = block;
            var text = run.node.data.slice(run.start, run.end);
            if (mode === 'upper') run.text = text.toLocaleUpperCase();
            else if (mode === 'lower') run.text = text.toLocaleLowerCase();
            else {
                run.text = Array.from(text.toLocaleLowerCase()).map(function (c) {
                    var letter = /[\p{L}\p{N}]/u.test(c);
                    var capital = letter && (mode === 'title' ? wordStart : sentenceStart);
                    if (letter) sentenceStart = false;
                    else if (/[.!?]/.test(c)) sentenceStart = true;
                    wordStart = !letter && c !== "'" && c !== '\u2019';
                    return capital ? c.toLocaleUpperCase() : c;
                }).join('');
            }
            run.old = text;
        });
        // The marker property is only there to give each change its own
        // `style`, which is how Undo and Redo find it; `read` drops it.
        var edits = editBlocks(CASE_MARKER, ++caseEdits);
        runs.forEach(function (run) {
            var edit = edits.find(function (edit) { return edit.block.contains(run.node); });
            run.node.replaceData(run.start, run.old.length, run.text);
            if (edit) edit.texts.push(run);
        });
        if (runs.length) {
            var first = runs[0], last = runs[runs.length - 1];
            window.getSelection().setBaseAndExtent(first.node, first.start, last.node, last.start + last.text.length);
        }
        reportAgain();
    }

    // --- Format painter ------------------------------------------------------

    var painter = null;

    function pickFormat() {
        ensureSelection();
        painter = { locked: false, state: state() };
        document.documentElement.style.cursor = 'copy';
        reportAgain();
    }

    /// The second click of a double-click: stay on until told otherwise.
    function lockFormat() {
        if (!painter) pickFormat();
        painter.locked = true;
        reportAgain();
    }

    function dropFormat() {
        painter = null;
        document.documentElement.style.cursor = '';
        reportAgain();
    }

    function applyPainter() {
        var selection = window.getSelection();
        if (!painter || !selection.rangeCount || selection.isCollapsed) return;
        var wanted = painter.state;
        exec('removeFormat');
        var now = state();
        [['bold', 'bold'], ['italic', 'italic'], ['underline', 'underline'], ['strikethrough', 'strikeThrough'], ['superscript', 'superscript'], ['subscript', 'subscript']].forEach(function (entry) {
            if (wanted[entry[0]] !== now[entry[0]]) exec(entry[1]);
        });
        if (wanted.fontFamily !== now.fontFamily) exec('fontName', wanted.fontFamily, true);
        if (wanted.color !== now.color) exec('foreColor', wanted.color, true);
        if (wanted.highlight !== now.highlight) exec('hiliteColor', wanted.highlight || 'transparent', true);
        if (wanted.sizePt !== now.sizePt) fontSize(wanted.sizePt);
        if (!painter.locked) dropFormat();
        reportAgain();
    }

    // --- Paste ---------------------------------------------------------------

    // How the next paste is treated: 'keep', 'merge' or 'text'.
    var pasteMode = 'keep';

    function setPasteMode(mode) {
        ensureSelection();
        pasteMode = mode;
        // An empty clipboard pastes nothing; the next Ctrl+V is a plain one.
        setTimeout(function () { pasteMode = 'keep'; }, 1000);
    }

    var MERGE_TAGS = 'a b strong i em u s strike del sub sup p div br hr h1 h2 h3 h4 h5 h6 ul ol li dl dt dd blockquote pre code table caption colgroup col thead tbody tfoot tr td th img'.split(' ');
    var MERGE_ATTRIBUTES = ['href', 'src', 'alt', 'colspan', 'rowspan', 'start'];
    var DROPPED = 'script,style,link,meta,title,base,iframe,frame,object,embed,applet,form,input,button,select,textarea,svg,math,video,audio,source,template,noscript';

    /// Pasted HTML made safe: nothing that runs, loads or fetches.
    function cleanHtml(html, merge) {
        var page = new DOMParser().parseFromString(html, 'text/html');
        var body = page.body;
        inlineStylesheets(page);
        if (merge) emphasisFromStyles(body);
        body.querySelectorAll(DROPPED).forEach(function (element) { element.remove(); });
        body.querySelectorAll('img').forEach(function (img) {
            if (!/^data:image\//i.test(img.getAttribute('src') || '')) img.replaceWith(document.createTextNode(img.getAttribute('alt') || ''));
        });
        Array.from(body.querySelectorAll('*')).forEach(function (element) {
            var tag = element.localName;
            // Word's `<o:p>` and friends, and anything Merge doesn't keep.
            if (tag.indexOf(':') >= 0 || (merge && MERGE_TAGS.indexOf(tag) < 0)) {
                element.replaceWith.apply(element, Array.from(element.childNodes));
                return;
            }
            Array.from(element.attributes).forEach(function (attribute) {
                var name = attribute.name;
                var keep = merge ? MERGE_ATTRIBUTES.indexOf(name) >= 0 : !/^on|^(id|class|srcset|background|contenteditable|xmlns.*)$/.test(name);
                if ((name === 'href') && !/^\s*(https?|mailto|tel):/i.test(attribute.value)) keep = false;
                if (!keep) element.removeAttribute(name);
            });
            if (element.hasAttribute('style')) cleanStyle(element);
        });
        var walker = document.createTreeWalker(body, NodeFilter.SHOW_COMMENT);
        var comments = [];
        while (walker.nextNode()) comments.push(walker.currentNode);
        comments.forEach(function (comment) { comment.remove(); });
        return body.innerHTML;
    }

    /// Word and LibreOffice keep the formatting in a `<style>` that isn't
    /// pasted; each rule is written into the elements it matches instead.
    function inlineStylesheets(page) {
        page.querySelectorAll('style').forEach(function (element) {
            var sheet = new CSSStyleSheet();
            try { sheet.replaceSync(element.textContent.replace(/<!--|-->/g, '')); } catch (_) { return; }
            Array.from(sheet.cssRules).reverse().forEach(function (rule) {
                if (!rule.selectorText || /[:*]|\bbody\b|\bhtml\b/.test(rule.selectorText)) return;
                page.body.querySelectorAll(rule.selectorText).forEach(function (match) {
                    match.setAttribute('style', rule.style.cssText + (match.getAttribute('style') || ''));
                });
            });
        });
    }

    /// Merge drops styles, so bold, italic and the like written as a style
    /// become the tags it keeps.
    function emphasisFromStyles(body) {
        Array.from(body.querySelectorAll('[style]')).forEach(function (element) {
            var style = element.style;
            var line = style.textDecorationLine || style.textDecoration || '';
            var plainWeight = /^(normal|[1-5]00)$/.test(style.fontWeight);
            if (plainWeight && /^(b|strong)$/.test(element.localName)) {
                element.replaceWith.apply(element, Array.from(element.childNodes));
                return;
            }
            if (/^h[1-6]$|^t(able|body|head|foot|r)$|^[uo]l$/.test(element.localName)) return;
            [
                ['b', /^(bold|bolder|[6-9]00)$/.test(style.fontWeight)],
                ['i', /^(italic|oblique)/.test(style.fontStyle)],
                ['u', /underline/.test(line) && element.localName !== 'a'],
                ['s', /line-through/.test(line)],
                ['sup', style.verticalAlign === 'super'],
                ['sub', style.verticalAlign === 'sub'],
            ].forEach(function (entry) {
                if (!entry[1] || element.closest(entry[0]) || element.querySelector(BLOCKS)) return;
                var wrapper = body.ownerDocument.createElement(entry[0]);
                wrapper.append.apply(wrapper, Array.from(element.childNodes));
                element.appendChild(wrapper);
            });
        });
    }

    function cleanStyle(element) {
        var kept = element.getAttribute('style').split(';').filter(function (rule) {
            return rule.trim() && !/^\s*mso-/i.test(rule) && !/url\s*\(|expression\s*\(|^\s*(position|-webkit-user-modify)\s*:/i.test(rule);
        });
        if (kept.length) element.setAttribute('style', kept.join(';'));
        else element.removeAttribute('style');
    }

    function insertImage(file) {
        var reader = new FileReader();
        reader.onload = function () {
            document.execCommand('insertHTML', false, '<img src="' + reader.result + '" alt="">');
        };
        reader.readAsDataURL(file);
    }

    function onPaste(event) {
        var mode = pasteMode;
        pasteMode = 'keep';
        var data = event.clipboardData;
        if (!data || mode === 'text') return;
        var html = data.getData('text/html');
        var clean = html ? cleanHtml(html, mode === 'merge') : '';
        var hasText = clean && new DOMParser().parseFromString(clean, 'text/html').body.textContent.trim();
        if (!hasText) {
            // Only now: spreadsheets and word processors offer a picture of
            // the text along with the text.
            var image = Array.from(data.items || []).find(function (item) { return item.type.indexOf('image/') === 0; });
            if (image) {
                event.preventDefault();
                insertImage(image.getAsFile());
                return;
            }
        }
        if (clean) {
            event.preventDefault();
            document.execCommand('insertHTML', false, clean);
        }
    }

    // --- State ---------------------------------------------------------------

    function visibleColor(value) {
        return !value || value === 'transparent' || /^rgba\(.*,\s*0\)$/.test(value) ? null : value;
    }

    /// The highlight behind `element`: a background on inline text, not a
    /// table cell's or the page's.
    function highlightAt(element) {
        for (var e = element; e && e !== document.body; e = e.parentElement) {
            var style = getComputedStyle(e);
            if (style.display !== 'inline') return null;
            var color = visibleColor(style.backgroundColor);
            if (color) return color;
        }
        return null;
    }

    function state() {
        var element = focusElement();
        var style = getComputedStyle(element);
        var selection = window.getSelection();
        var collapsed = !selection.rangeCount || selection.isCollapsed;
        var block = element.closest('h1,h2,h3,h4,h5,h6,pre,p,div,li,td,th');
        var tag = element.closest('h1,h2,h3,h4,h5,h6,pre');
        var line = getComputedStyle(block && document.body.contains(block) ? block : element);
        var align = line.textAlign.replace('-webkit-', '');
        if (align === 'start' || align === 'auto') align = line.direction === 'rtl' ? 'right' : 'left';
        if (align === 'end') align = line.direction === 'rtl' ? 'left' : 'right';
        return {
            bold: document.queryCommandState('bold'),
            italic: document.queryCommandState('italic'),
            underline: document.queryCommandState('underline'),
            strikethrough: document.queryCommandState('strikeThrough'),
            superscript: document.queryCommandState('superscript'),
            subscript: document.queryCommandState('subscript'),
            bullets: document.queryCommandState('insertUnorderedList'),
            numbering: document.queryCommandState('insertOrderedList'),
            quote: !!enclosingQuote(element),
            align: align,
            block: tag ? tag.localName : 'p',
            lineHeight: line.lineHeight === 'normal' ? null : Math.round(parseFloat(line.lineHeight) / parseFloat(line.fontSize) * 100) / 100,
            direction: line.direction,
            // With a caret, a font or colour just chosen counts already.
            fontFamily: (collapsed && document.queryCommandValue('fontName')) || style.fontFamily,
            sizePt: pendingSize ? pendingSize.pt : Math.round(parseFloat(style.fontSize) * 7.5) / 10,
            color: (collapsed && document.queryCommandValue('foreColor')) || style.color,
            highlight: (collapsed && visibleColor(document.queryCommandValue('backColor'))) || highlightAt(element),
            painting: !!painter,
            canUndo: document.queryCommandEnabled('undo'),
            canRedo: document.queryCommandEnabled('redo'),
        };
    }

    var reportQueued = false;
    var lastReport = '';

    function reportSoon() {
        if (reportQueued) return;
        reportQueued = true;
        // A timer rather than a frame: a hidden page draws no frames.
        setTimeout(function () {
            reportQueued = false;
            var handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.lookoutEditor;
            var json = JSON.stringify(state());
            if (!handler || json === lastReport) return;
            lastReport = json;
            handler.postMessage(json);
        }, 16);
    }

    /// After a command: the toolbar's button has flipped by itself, so it is
    /// told the state even if that didn't change.
    function reportAgain() {
        lastReport = '';
        reportSoon();
    }

    // --- Reading back --------------------------------------------------------

    /// The content to send or save, read from a copy: the page itself (and
    /// its Undo history) is left alone.
    function read() {
        var clone = document.body.cloneNode(true);
        normaliseClone(clone);
        // Inline images are `data:` URIs while composing (the compose view
        // has no `cid:` handler); in what is sent they are `cid:` parts.
        var images = [];
        var seen = {};
        clone.querySelectorAll('img[src^="data:"]').forEach(function (img) {
            var m = /^data:([^;,]+)(;base64)?,(.*)$/s.exec(img.getAttribute('src'));
            if (!m || !m[2]) return;
            var contentType = m[1], data = m[3];
            var hash = 0;
            for (var i = 0; i < data.length; i++) { hash = ((hash << 5) - hash + data.charCodeAt(i)) | 0; }
            var cid = 'img-' + Math.abs(hash) + '@lookout.local';
            if (!seen[cid]) { seen[cid] = true; images.push({ cid: cid, contentType: contentType, data: data }); }
            img.setAttribute('src', 'cid:' + cid);
        });
        return JSON.stringify({ html: clone.innerHTML, text: document.body.innerText, images: images });
    }

    /// `<font>` becomes a styled `<span>`, and a direction gets the `dir`
    /// attribute that more mail programs understand.
    function normaliseClone(clone) {
        normaliseFontSizes(clone);
        clone.querySelectorAll('font').forEach(function (font) {
            var span = document.createElement('span');
            if (font.hasAttribute('style')) span.setAttribute('style', font.getAttribute('style'));
            if (font.getAttribute('face') && !span.style.fontFamily) span.style.fontFamily = font.getAttribute('face');
            if (font.getAttribute('color') && !span.style.color) span.style.color = font.getAttribute('color');
            span.append.apply(span, Array.from(font.childNodes));
            font.replaceWith(span);
        });
        clone.querySelectorAll('[style*="' + CASE_MARKER + '"]').forEach(function (element) {
            element.style.removeProperty(CASE_MARKER);
            if (!element.getAttribute('style')) element.removeAttribute('style');
        });
        clone.querySelectorAll('[style*="direction"]').forEach(function (element) {
            if (element.style.direction) element.setAttribute('dir', element.style.direction);
        });
    }

    // --- Listeners -----------------------------------------------------------

    document.addEventListener('paste', onPaste);
    // Files dropped on the page are handled by the composer, not WebKit.
    document.addEventListener('dragover', function (event) { event.preventDefault(); });
    document.addEventListener('drop', function (event) { event.preventDefault(); });

    document.addEventListener('input', function (event) {
        if (probing) return;
        if (event.inputType === 'historyUndo' || event.inputType === 'historyRedo') {
            pendingSize = null;
            replayDirectEdits(event.inputType === 'historyUndo');
            normaliseFontSizes(document.body);
        } else {
            // A new edit ends what Redo could bring back.
            directEdits = directEdits.filter(function (edit) { return !edit.undone; });
            if (pendingSize && convertMarkers(pendingSize.marker, pendingSize.pt)) pendingSize = null;
        }
        reportSoon();
    });

    document.addEventListener('selectionchange', function () {
        // The caret went elsewhere, and WebKit forgot the size with it. After
        // Enter it still remembers, though the caret moved too.
        if (pendingSize) setTimeout(function () {
            if (pendingSize && String(document.queryCommandValue('fontSize')) !== String(pendingSize.marker)) pendingSize = null;
        }, 0);
        reportSoon();
    });
    document.addEventListener('mouseup', function () { setTimeout(applyPainter, 0); });
    document.addEventListener('keyup', function (event) {
        if (painter && event.shiftKey === false && event.key === 'Shift') applyPainter();
        reportSoon();
    });

    normaliseFontSizes(document.body);

    window.lookoutEditor = {
        command: command,
        fontSize: fontSize,
        blockStyle: blockStyle,
        toggleQuote: toggleQuote,
        changeCase: changeCase,
        pickFormat: pickFormat,
        lockFormat: lockFormat,
        dropFormat: dropFormat,
        applyPainter: applyPainter,
        setPasteMode: setPasteMode,
        cleanHtml: cleanHtml,
        state: state,
        read: read,
    };
    reportSoon();
})();
