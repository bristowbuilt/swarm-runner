'use strict';
const fs = require('fs');
const path = require('path');
const { createRequire } = require('module');

const MISSING_MARKER = 'SWARM_VISUAL_QA_MISSING_TOOL:';

function failMissing(msg) {
  process.stderr.write(`${MISSING_MARKER} ${msg}\n`);
  process.exit(2);
}

function loadPlaywright() {
  const paths = [process.cwd(), ...module.paths];
  if (process.env.NODE_PATH) {
    for (const p of process.env.NODE_PATH.split(path.delimiter)) {
      if (p) paths.push(p);
    }
  }
  for (const pkg of ['playwright', 'playwright-core']) {
    try { return require(require.resolve(pkg, { paths })); } catch (_) {}
    try { return createRequire(path.join(process.cwd(), 'package.json'))(pkg); } catch (_) {}
  }
  return null;
}

function slug(s) {
  return String(s || 'step')
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, '-')
    .replace(/^-|-$/g, '')
    .slice(0, 40) || 'step';
}

async function runStep(page, step, idx, vpName, outDir, baseUrl, extraShots, timeoutMs) {
  const act = step.action;
  if (act === 'click') {
    await page.locator(step.selector).first().click({ timeout: timeoutMs });
  } else if (act === 'fill') {
    await page.locator(step.selector).first().fill(String(step.value || ''), { timeout: timeoutMs });
  } else if (act === 'press') {
    await page.locator(step.selector).first().press(String(step.key || 'Enter'), { timeout: timeoutMs });
  } else if (act === 'navigate') {
    const target = /^https?:\/\//i.test(step.path_or_url)
      ? step.path_or_url
      : new URL(step.path_or_url, baseUrl).toString();
    await page.goto(target, { waitUntil: 'load', timeout: timeoutMs });
  } else if (act === 'wait_for_text') {
    await page.getByText(step.text).first().waitFor({ state: 'visible', timeout: timeoutMs });
  } else if (act === 'wait_for_selector') {
    await page.locator(step.selector).first().waitFor({ state: 'visible', timeout: timeoutMs });
  } else if (act === 'assert_visible') {
    const ok = await page.locator(step.selector).first().isVisible();
    if (!ok) throw new Error(`selector not visible: ${step.selector}`);
  } else if (act === 'assert_text') {
    const txt = (await page.locator(step.selector).first().textContent({ timeout: timeoutMs })) || '';
    if (!txt.includes(step.contains)) {
      throw new Error(`selector '${step.selector}' text did not contain '${step.contains}'`);
    }
  } else if (act === 'screenshot') {
    const shotPath = path.resolve(outDir, `${vpName}-step-${idx + 1}-${slug(step.label)}.png`);
    await page.screenshot({ path: shotPath, fullPage: true, timeout: timeoutMs });
    extraShots.push({ label: `${vpName} ${step.label}`, path: shotPath });
  }
}

async function main() {
  const configPath = process.argv[2];
  if (!configPath) {
    process.stderr.write('missing config path\n');
    process.exit(1);
  }
  const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  const overallMs = Math.max(1000, Number(config.overall_timeout_ms) || 120000);
  const perVpMs = Math.max(1000, Number(config.per_viewport_timeout_ms) || 25000);
  const timer = setTimeout(() => {
    process.stderr.write(`interactive QA timed out after ${overallMs}ms\n`);
    process.exit(124);
  }, overallMs);
  if (typeof timer.unref === 'function') timer.unref();

  const pw = loadPlaywright();
  if (!pw || !pw.chromium) {
    failMissing('Playwright is not installed. Run `npm install -D playwright && npx playwright install chromium`.');
  }
  let browser;
  try {
    browser = await pw.chromium.launch({ headless: true });
  } catch (err) {
    const msg = String(err && err.message ? err.message : err);
    if (/executable doesn't exist|browserType\.launch|Failed to launch|playwright install|ENOENT/i.test(msg)) {
      failMissing(`Playwright Chromium binary unavailable (${msg}). Run \`npx playwright install chromium\`.`);
    }
    throw err;
  }

  const checks = [];
  const steps = Array.isArray(config.steps) ? config.steps : [];
  try {
    for (const vp of config.viewports) {
      const context = await browser.newContext({
        viewport: { width: vp.width, height: vp.height },
        colorScheme: vp.color_scheme,
      });
      const page = await context.newPage();
      page.setDefaultTimeout(perVpMs);
      page.setDefaultNavigationTimeout(perVpMs);
      const consoleErrors = [];
      const pageErrors = [];
      const failedRequests = [];
      const stepErrors = [];
      const extraScreenshots = [];
      page.on('console', m => { if (m.type() === 'error') consoleErrors.push(m.text()); });
      page.on('pageerror', e => pageErrors.push(String(e && e.message ? e.message : e)));
      page.on('requestfailed', req => {
        const failure = req.failure();
        failedRequests.push(`${req.method()} ${req.url()} (${failure ? failure.errorText : 'failed'})`);
      });
      page.on('response', res => {
        if (res.status() >= 400) {
          failedRequests.push(`${res.request().method()} ${res.url()} -> HTTP ${res.status()}`);
        }
      });
      await context.addInitScript(() => {
        window.__swarmCls = 0;
        try {
          const obs = new PerformanceObserver(list => {
            for (const entry of list.getEntries()) {
              if (!entry.hadRecentInput) window.__swarmCls += entry.value || 0;
            }
          });
          obs.observe({ type: 'layout-shift', buffered: true });
        } catch (_) {
          window.__swarmCls = null;
        }
      });
      const screenshotPath = path.resolve(config.out_dir, `${vp.name}.png`);
      let brokenImages = [];
      let horizontalOverflowPx = 0;
      let cls = null;
      try {
        try {
          await page.goto(config.url, { waitUntil: 'networkidle', timeout: perVpMs });
        } catch (navErr) {
          if (/Timeout/i.test(String(navErr && navErr.message ? navErr.message : navErr))) {
            await page.goto(config.url, { waitUntil: 'load', timeout: perVpMs });
          } else {
            throw navErr;
          }
        }
        await page.screenshot({ path: screenshotPath, fullPage: true, timeout: perVpMs });
        for (let i = 0; i < steps.length; i++) {
          try {
            await runStep(page, steps[i], i, vp.name, config.out_dir, config.url, extraScreenshots, perVpMs);
          } catch (sErr) {
            stepErrors.push(`step #${i + 1} (${steps[i].action}): ${String(sErr && sErr.message ? sErr.message : sErr)}`);
            break;
          }
        }
        const metrics = await page.evaluate(() => {
          const broken = [];
          for (const img of Array.from(document.querySelectorAll('img'))) {
            if (!img.complete || img.naturalWidth === 0) {
              broken.push(img.currentSrc || img.getAttribute('src') || img.alt || '<img without src>');
            }
          }
          const overflow = Math.round(
            (document.documentElement ? document.documentElement.scrollWidth : 0) - window.innerWidth
          );
          const clsVal = typeof window.__swarmCls === 'number'
            ? Number(window.__swarmCls.toFixed(4))
            : null;
          return { brokenImages: broken, horizontalOverflowPx: overflow, cls: clsVal };
        });
        brokenImages = metrics.brokenImages;
        horizontalOverflowPx = metrics.horizontalOverflowPx;
        cls = metrics.cls;
      } catch (vpErr) {
        pageErrors.push(String(vpErr && vpErr.message ? vpErr.message : vpErr));
      } finally {
        await context.close();
      }
      checks.push({
        name: vp.name,
        width: vp.width,
        height: vp.height,
        color_scheme: vp.color_scheme,
        screenshot_path: fs.existsSync(screenshotPath) ? screenshotPath : '',
        console_errors: consoleErrors,
        page_errors: pageErrors,
        broken_images: brokenImages,
        failed_requests: failedRequests,
        step_errors: stepErrors,
        extra_screenshots: extraScreenshots,
        horizontal_overflow_px: horizontalOverflowPx,
        cls,
      });
    }
  } finally {
    await browser.close();
  }
  fs.writeFileSync(config.result_path, JSON.stringify(checks, null, 2), 'utf8');
}

main().catch(err => {
  process.stderr.write(`${String(err && err.stack ? err.stack : err)}\n`);
  process.exit(1);
});
