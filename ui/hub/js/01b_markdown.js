// =========================================================
// ZERO-DEPENDENCY GFM MARKDOWN RENDERER (STRICT XSS DEFENSE)
// =========================================================
const MD_TOKEN_PREFIX = '\u0000MDT';
const MD_TOKEN_SUFFIX = '\u0000';

function escMd(s) {
  return String(s == null ? '' : s)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function sanitizeFenceLang(rawInfo) {
  const token = String(rawInfo || '').trim().split(/\s+/)[0] || '';
  const display = token.replace(/[^A-Za-z0-9_.+#-]/g, '').slice(0, 24);
  const cls = display.toLowerCase().replace(/[^a-z0-9_-]/g, '');
  return { display, cls };
}

function classifyMdUrl(rawUrl) {
  const trimmed = String(rawUrl || '').trim();
  if (!trimmed) return { kind: 'unsafe' };
  // Reject control chars, whitespace, HTML quotes/tags, or backticks inside URLs.
  for (let i = 0; i < trimmed.length; i++) {
    const code = trimmed.charCodeAt(i);
    if (code <= 32 || code === 127) return { kind: 'unsafe' };
    const ch = trimmed[i];
    if (ch === '"' || ch === "'" || ch === '<' || ch === '>' || ch === '`') {
      return { kind: 'unsafe' };
    }
  }
  const colonIdx = trimmed.indexOf(':');
  if (colonIdx <= 0) return { kind: 'unsafe' };
  const scheme = trimmed.slice(0, colonIdx).toLowerCase();
  const rest = trimmed.slice(colonIdx + 1);
  if (scheme === 'file' && rest.startsWith('///')) {
    return { kind: 'file' };
  }
  if ((scheme === 'http' || scheme === 'https') && rest.startsWith('//') && rest.length > 2) {
    if (rest[2] === '/') return { kind: 'unsafe' };
    return { kind: 'http', href: escMd(trimmed) };
  }
  return { kind: 'unsafe' };
}

function stashMdToken(tokens, html) {
  const idx = tokens.length;
  tokens.push(html);
  return MD_TOKEN_PREFIX + idx + MD_TOKEN_SUFFIX;
}

function restoreMdTokens(text, tokens) {
  let out = text;
  let guard = 0;
  while (out.includes(MD_TOKEN_PREFIX) && guard < 8) {
    out = out.replace(/\u0000MDT(\d+)\u0000/g, (_, idx) => tokens[Number(idx)] || '');
    guard++;
  }
  return out;
}

function extractCodeSpans(src, tokens) {
  let out = '';
  let i = 0;
  while (i < src.length) {
    if (src[i] !== '`') {
      out += src[i++];
      continue;
    }
    let ticks = 0;
    while (i + ticks < src.length && src[i + ticks] === '`') ticks++;
    const delim = '`'.repeat(ticks);
    const closeIdx = src.indexOf(delim, i + ticks);
    if (closeIdx === -1) {
      out += delim;
      i += ticks;
      continue;
    }
    let inner = src.slice(i + ticks, closeIdx);
    if (inner.length >= 2 && inner.startsWith(' ') && inner.endsWith(' ') && inner.trim().length > 0) {
      inner = inner.slice(1, -1);
    }
    out += stashMdToken(tokens, `<code>${escMd(inner)}</code>`);
    i = closeIdx + ticks;
  }
  return out;
}

function applyInlineFormatting(escapedText) {
  let s = escapedText;
  s = s.replace(/\*\*\*([^\s*](?:[^*]*[^\s*])?|[^\s*])\*\*\*/g, '<strong><em>$1</em></strong>');
  s = s.replace(/\*\*([^\s*](?:[^*]*[^\s*])?|[^\s*])\*\*/g, '<strong>$1</strong>');
  s = s.replace(/(^|[^\w\u0000])__([^\s_](?:[^_]*[^\s_])?|[^\s_])__(?=[^\w\u0000]|$)/g, '$1<strong>$2</strong>');
  s = s.replace(/~~([^\s~](?:[^~]*[^\s~])?|[^\s~])~~/g, '<del>$1</del>');
  s = s.replace(/\*([^\s*](?:[^*]*[^\s*])?|[^\s*])\*/g, '<em>$1</em>');
  s = s.replace(/(^|[^\w\u0000])_([^\s_](?:[^_]*[^\s_])?|[^\s_])_(?=[^\w\u0000]|$)/g, '$1<em>$2</em>');
  return s;
}

function extractMdLinks(src, tokens) {
  let out = '';
  let i = 0;
  while (i < src.length) {
    if (src[i] !== '[') {
      out += src[i++];
      continue;
    }
    // Find matching closing ']' (allowing balanced nested brackets).
    let depth = 1;
    let j = i + 1;
    while (j < src.length && depth > 0) {
      if (src[j] === '\\' && j + 1 < src.length) { j += 2; continue; }
      if (src[j] === '[') depth++;
      else if (src[j] === ']') depth--;
      j++;
    }
    if (depth !== 0 || j >= src.length || src[j] !== '(') {
      out += src[i++];
      continue;
    }
    const labelRaw = src.slice(i + 1, j - 1);
    // Find matching closing ')' with balanced parentheses.
    let pDepth = 1;
    let k = j + 1;
    while (k < src.length && pDepth > 0) {
      if (src[k] === '\\' && k + 1 < src.length) { k += 2; continue; }
      if (src[k] === '(') pDepth++;
      else if (src[k] === ')') pDepth--;
      k++;
    }
    if (pDepth !== 0) {
      out += src[i++];
      continue;
    }
    const urlRaw = src.slice(j + 1, k - 1);
    const info = classifyMdUrl(urlRaw);
    const labelHtml = restoreMdTokens(applyInlineFormatting(escMd(labelRaw)), tokens);
    let rendered;
    if (info.kind === 'file') {
      rendered = `<code>${restoreMdTokens(escMd(labelRaw), tokens)}</code>`;
    } else if (info.kind === 'http') {
      rendered = `<a href="${info.href}" target="_blank" rel="noopener noreferrer">${labelHtml}</a>`;
    } else {
      rendered = labelHtml;
    }
    out += stashMdToken(tokens, rendered);
    i = k;
  }
  return out;
}

function renderInlineMd(raw) {
  const clean = String(raw == null ? '' : raw).replace(/\u0000/g, '');
  const tokens = [];
  const noCode = extractCodeSpans(clean, tokens);
  const noLinks = extractMdLinks(noCode, tokens);
  const formatted = applyInlineFormatting(escMd(noLinks));
  return restoreMdTokens(formatted, tokens);
}

function splitGfmTableRow(line) {
  let s = String(line || '').trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|') && !s.endsWith('\\|')) s = s.slice(0, -1);
  const cells = [];
  let cur = '';
  let inCode = false;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (ch === '\\' && i + 1 < s.length && s[i + 1] === '|') {
      cur += '|';
      i++;
      continue;
    }
    if (ch === '`') {
      inCode = !inCode;
      cur += ch;
      continue;
    }
    if (ch === '|' && !inCode) {
      cells.push(cur.trim());
      cur = '';
      continue;
    }
    cur += ch;
  }
  cells.push(cur.trim());
  return cells;
}

function parseGfmTableAlignments(line) {
  if (!line || !line.includes('|')) return null;
  const cells = splitGfmTableRow(line);
  if (!cells.length) return null;
  const aligns = [];
  for (const c of cells) {
    if (!/^:?-{1,}:?$/.test(c)) return null;
    const left = c.startsWith(':');
    const right = c.endsWith(':');
    if (left && right) aligns.push('center');
    else if (right) aligns.push('right');
    else if (left) aligns.push('left');
    else aligns.push('left');
  }
  return aligns;
}

function isFenceOpen(line) {
  const m = line.match(/^[ ]{0,3}(`{3,}|~{3,})(.*)$/);
  if (!m) return null;
  if (m[1][0] === '`' && m[2].includes('`')) return null;
  return { ch: m[1][0], len: m[1].length, info: m[2] };
}

function isFenceClose(line, ch, minLen) {
  const trimmed = line.replace(/^[ ]{0,3}/, '');
  let count = 0;
  while (count < trimmed.length && trimmed[count] === ch) count++;
  return count >= minLen && /^[ \t]*$/.test(trimmed.slice(count));
}

function isHorizontalRule(line) {
  return /^[ ]{0,3}(?:(-[ \t]*){3,}|(\*[ \t]*){3,}|(_[ \t]*){3,})$/.test(line);
}

function matchListItem(line) {
  if (isHorizontalRule(line)) return null;
  const ul = line.match(/^([ \t]*)([-*+])[ \t]+(.*)$/);
  if (ul) return { tag: 'ul', indent: countIndent(ul[1]), text: ul[3] };
  const ol = line.match(/^([ \t]*)(\d+)\.[ \t]+(.*)$/);
  if (ol) return { tag: 'ol', indent: countIndent(ol[1]), text: ol[3] };
  return null;
}

function countIndent(ws) {
  let n = 0;
  for (let i = 0; i < ws.length; i++) n += ws[i] === '\t' ? 2 : 1;
  return n;
}

function isBlockStart(lines, idx) {
  const line = lines[idx];
  if (!line.trim()) return true;
  if (isFenceOpen(line)) return true;
  if (/^[ ]{0,3}#{1,6}\s+/.test(line)) return true;
  if (isHorizontalRule(line)) return true;
  if (/^[ ]{0,3}>/.test(line)) return true;
  if (matchListItem(line)) return true;
  if (line.includes('|') && idx + 1 < lines.length && parseGfmTableAlignments(lines[idx + 1])) {
    return true;
  }
  return false;
}

function renderCodeBlockHtml(info, bodyLines) {
  const { display, cls } = sanitizeFenceLang(info);
  const label = escMd(display || 'code');
  const clsAttr = cls ? ` class="language-${cls}"` : '';
  const codeHtml = escMd(bodyLines.join('\n'));
  return `<div class="md-code"><div class="md-code-head"><span class="md-code-lang">${label}</span><button type="button" class="md-copy-btn" data-copy-code="1">Copy</button></div><pre><code${clsAttr}>${codeHtml}</code></pre></div>`;
}

function renderListBlock(lines, startIdx) {
  const stack = [];
  let html = '';
  let i = startIdx;

  const closeTop = () => {
    const top = stack.pop();
    if (!top) return;
    if (top.liOpen) html += '</li>';
    html += `</${top.tag}>`;
  };

  while (i < lines.length) {
    const item = matchListItem(lines[i]);
    if (!item) break;
    if (!stack.length) {
      html += `<${item.tag}>`;
      stack.push({ tag: item.tag, indent: item.indent, liOpen: false });
    } else if (item.indent > stack[stack.length - 1].indent) {
      html += `<${item.tag}>`;
      stack.push({ tag: item.tag, indent: item.indent, liOpen: false });
    } else {
      while (stack.length > 1 && item.indent < stack[stack.length - 1].indent) {
        closeTop();
      }
      const top = stack[stack.length - 1];
      if (top.tag !== item.tag) {
        closeTop();
        html += `<${item.tag}>`;
        stack.push({ tag: item.tag, indent: item.indent, liOpen: false });
      } else if (top.liOpen) {
        html += '</li>';
        top.liOpen = false;
      }
    }

    const cur = stack[stack.length - 1];
    const task = item.tag === 'ul' ? item.text.match(/^\[([ xX])\][ \t]+(.*)$/) : null;
    if (task) {
      const checked = task[1].toLowerCase() === 'x' ? ' checked' : '';
      html += `<li class="md-task-item"><input type="checkbox" class="md-task-box" disabled${checked}><span>${renderInlineMd(task[2])}</span>`;
    } else {
      html += `<li>${renderInlineMd(item.text)}`;
    }
    cur.liOpen = true;
    i++;
  }

  while (stack.length) closeTop();
  return { html, nextIdx: i };
}

function renderTableBlock(lines, startIdx, aligns) {
  const headers = splitGfmTableRow(lines[startIdx]);
  const colCount = Math.max(headers.length, aligns.length);
  const alignAt = idx => aligns[idx] || 'left';

  let thead = '<thead><tr>';
  for (let c = 0; c < colCount; c++) {
    thead += `<th style="text-align:${alignAt(c)}">${renderInlineMd(headers[c] || '')}</th>`;
  }
  thead += '</tr></thead>';

  let tbody = '<tbody>';
  let i = startIdx + 2;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim() || !line.includes('|')) break;
    if (isFenceOpen(line) || /^[ ]{0,3}#{1,6}\s+/.test(line) || isHorizontalRule(line) || /^[ ]{0,3}>/.test(line)) {
      break;
    }
    const row = splitGfmTableRow(line);
    tbody += '<tr>';
    for (let c = 0; c < colCount; c++) {
      tbody += `<td style="text-align:${alignAt(c)}">${renderInlineMd(row[c] || '')}</td>`;
    }
    tbody += '</tr>';
    i++;
  }
  tbody += '</tbody>';
  return {
    html: `<div class="md-table-wrap"><table>${thead}${tbody}</table></div>`,
    nextIdx: i
  };
}

function renderMarkdownBlocks(text) {
  const lines = text.split('\n');
  const out = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
      continue;
    }

    const fence = isFenceOpen(line);
    if (fence) {
      const body = [];
      i++;
      while (i < lines.length && !isFenceClose(lines[i], fence.ch, fence.len)) {
        body.push(lines[i]);
        i++;
      }
      if (i < lines.length) i++;
      out.push(renderCodeBlockHtml(fence.info, body));
      continue;
    }

    const heading = line.match(/^[ ]{0,3}(#{1,6})\s+(.+?)\s*#*\s*$/);
    if (heading) {
      const level = heading[1].length;
      out.push(`<h${level}>${renderInlineMd(heading[2])}</h${level}>`);
      i++;
      continue;
    }

    if (isHorizontalRule(line)) {
      out.push('<hr>');
      i++;
      continue;
    }

    if (/^[ ]{0,3}>/.test(line)) {
      const qLines = [];
      while (i < lines.length && /^[ ]{0,3}>/.test(lines[i])) {
        qLines.push(lines[i].replace(/^[ ]{0,3}>[ ]?/, ''));
        i++;
      }
      out.push(`<blockquote>${renderMarkdownBlocks(qLines.join('\n'))}</blockquote>`);
      continue;
    }

    if (line.includes('|') && i + 1 < lines.length) {
      const aligns = parseGfmTableAlignments(lines[i + 1]);
      if (aligns) {
        const tbl = renderTableBlock(lines, i, aligns);
        out.push(tbl.html);
        i = tbl.nextIdx;
        continue;
      }
    }

    if (matchListItem(line)) {
      const lst = renderListBlock(lines, i);
      out.push(lst.html);
      i = lst.nextIdx;
      continue;
    }

    const para = [line];
    i++;
    while (i < lines.length && !isBlockStart(lines, i)) {
      para.push(lines[i]);
      i++;
    }
    out.push(`<p>${para.map(l => renderInlineMd(l)).join('<br>')}</p>`);
  }

  return out.join('');
}

function renderMarkdown(raw) {
  const text = String(raw == null ? '' : raw).replace(/\r\n?/g, '\n');
  if (!text.trim()) return '';
  return renderMarkdownBlocks(text) || `<p>${escMd(text)}</p>`;
}
