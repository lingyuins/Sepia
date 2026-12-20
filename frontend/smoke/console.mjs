import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { once } from 'node:events'
import { mkdir, mkdtemp, rm } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright-core'
import { createServer as createVite } from 'vite'

const binary = process.env.SEPIA_SMOKE_GATEWAY
assert(binary, 'Set SEPIA_SMOKE_GATEWAY to a built sepia-gateway executable')
const scriptDirectory = dirname(fileURLToPath(import.meta.url))
const frontendDirectory = resolve(scriptDirectory, '..')
const password = randomBytes(20).toString('hex')
const token = randomBytes(24).toString('hex')
const secret = randomBytes(24).toString('hex')
const directory = await mkdtemp(join(tmpdir(), 'sepia-smoke-'))
const upstream = createServer((request, response) => {
  request.resume()
  response.setHeader('content-type', 'application/json')
  if (request.url === '/v1/models') return response.end(JSON.stringify({ data: [{ id: 'smoke-model' }, { id: 'smoke-model-v2' }] }))
  if (request.url !== '/v1/chat/completions') return response.writeHead(404).end('{}')
  response.end(JSON.stringify({
    id: 'chatcmpl-smoke', object: 'chat.completion', model: 'smoke-model',
    choices: [{ index: 0, message: { role: 'assistant', content: 'Smoke response' }, finish_reason: 'stop' }],
    usage: { prompt_tokens: 60, completion_tokens: 40, total_tokens: 100 },
  }))
})

let browser, gateway, vite
const errors = []
const button = (page, name) => page.getByRole('button', { name, exact: true })
async function navigate(page, name) {
  await page.locator('.nav-item').filter({ has: page.getByText(name, { exact: true }) }).click()
  await page.waitForURL('**/#' + name)
}
async function login(username) {
  const page = await browser.newPage({ viewport: { width: 1440, height: 960 } })
  page.setDefaultTimeout(20000)
  page.on('pageerror', (error) => errors.push(error.message))
  await page.goto(vite.resolvedUrls.local[0])
  await page.locator('#gateway-username').fill(username)
  await page.locator('#gateway-password').fill(password)
  await page.locator('form button[type=submit]').click()
  await page.locator('.nav-item').first().waitFor()
  console.log('Login:', username)
  return page
}
async function management(page, path, data) {
  const response = await page.request.fetch(new URL('/api/v1/' + path, page.url()).href, {
    method: data ? 'POST' : 'GET', data,
  })
  assert(response.ok(), path + ' returned HTTP ' + response.status())
  return response.json()
}
async function edit(page, destination, field, name, id) {
  await navigate(page, destination)
  await button(page, 'Edit ' + name).click()
  const dialog = page.getByRole('dialog')
  const input = dialog.getByLabel(field, { exact: true })
  await input.waitFor()
  assert.equal(await input.inputValue(), name)
  await input.fill(name + ' edited')
  await dialog.locator('button[type=submit]').click()
  await dialog.waitFor({ state: 'hidden' })
  await button(page, 'Edit ' + name + ' edited').waitFor()
  const path = destination === 'Routing' ? 'routes' : destination.toLowerCase()
  const saved = (await management(page, path)).find((item) => item.id === id)
  assert.equal(saved?.name, name + ' edited')
  console.log('Persisted edit:', destination)
}
async function checkManualRoute(page, providerId, routeId) {
  const dialog = page.getByRole('dialog')
  const open = button(page, 'Edit Group edited')
  const catalog = dialog.locator('.candidate-provider-models')
  const save = async () => {
    await dialog.locator('button[type=submit]').click()
    await dialog.waitFor({ state: 'hidden' })
  }
  await open.click()
  await button(dialog, 'Remove smoke-*').click()
  await dialog.locator('.pattern-input-row input').fill('*')
  await button(dialog, 'Add pattern').click()
  await save()
  await open.click()
  await button(dialog, 'Remove *').click()
  await button(catalog, 'smoke-model-v2').click()
  await save()
  await management(page, `providers/${providerId}/models/sync`, {})
  await page.reload()
  const saved = (await management(page, 'routes')).find((item) => item.id === routeId)
  assert.deepEqual(saved.patterns, [])
  assert.deepEqual(saved.candidates, [[providerId, 'smoke-model']])
  await page.locator('.route-match').getByText('No patterns', { exact: true }).waitFor()
  await open.click()
  await button(catalog, 'smoke-model').waitFor()
  assert.equal(await button(dialog, 'Remove *').count(), 0)
  await page.keyboard.press('Escape')
  await dialog.waitFor({ state: 'hidden' })
  console.log('Cleared wildcard and manual candidates survived sync and reload')
}
async function checkViewer() {
  const viewer = await login('viewer')
  for (const [destination, name, remove] of [
    ['Providers', 'Source edited', 'Remove Source edited permanently?'],
    ['Routing', 'Group edited', 'Delete Group edited'],
  ]) {
    await navigate(viewer, destination)
    assert(await button(viewer, 'Edit ' + name).isDisabled())
    assert(await button(viewer, remove).isDisabled())
    assert(await viewer.getByRole('switch', { name: 'Toggle ' + name }).isDisabled())
  }
  await navigate(viewer, 'Plugins')
  assert(await button(viewer, 'Install plugin').isDisabled())
  await viewer.close()
  console.log('Viewer controls disabled')
}

try {
  upstream.listen(0, '127.0.0.1')
  await once(upstream, 'listening')
  const endpoint = 'http://127.0.0.1:' + upstream.address().port + '/v1'
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^SEPIA_/i.test(key) && !/^(?:https?|all|no)_proxy$/i.test(key)))
  await mkdir(join(directory, 'data'))
  gateway = spawn(resolve(binary), [], {
    cwd: directory, windowsHide: true, stdio: ['ignore', 'pipe', 'inherit'],
    env: {
      ...env, SEPIA_LISTEN: '127.0.0.1:0', SEPIA_BOOTSTRAP_TOKEN: token, SEPIA_DATA_DIR: join(directory, 'data'),
      SEPIA_FRONTEND_DIR: join(frontendDirectory, 'dist'),
      SEPIA_MASTER_KEY: randomBytes(32).toString('base64'), SEPIA_HTTP_LOOPBACK_COOKIE: 'true',
      SEPIA_METADATA_SOURCE: endpoint, SEPIA_LITELLM_SOURCE: endpoint, SEPIA_OPENROUTER_SOURCE: endpoint,
    },
  })
  const base = await new Promise((ready, reject) => {
    const timeout = setTimeout(() => reject(new Error('Gateway startup timed out')), 30000)
    gateway.once('error', reject)
    gateway.once('exit', (code) => { clearTimeout(timeout); reject(new Error('Gateway exited: ' + code)) })
    let output = ''
    gateway.stdout.on('data', (chunk) => {
      output += chunk
      const match = output.match(/listening on (http:\/\/127\.0\.0\.1:\d+)/)
      if (match) { clearTimeout(timeout); ready(match[1]) }
    })
  })
  const setup = await fetch(base + '/api/v1/auth/bootstrap', {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: 'admin', password, token }),
  })
  assert.equal(setup.status, 200)
  process.env.SEPIA_GATEWAY_URL = base
  vite = await createVite({
    root: frontendDirectory,
    configFile: join(frontendDirectory, 'vite.config.ts'),
    server: { host: '127.0.0.1', port: 0, strictPort: true },
    logLevel: 'error',
  })
  await vite.listen()
  const executablePath = process.env.SEPIA_SMOKE_BROWSER
  const launchArgs = process.env.CI ? ['--no-sandbox', '--disable-dev-shm-usage'] : []
  browser = executablePath
    ? await chromium.launch({ executablePath, args: launchArgs })
    : await chromium.launch({ channel: 'chrome', args: launchArgs }).catch(() => chromium.launch({ args: launchArgs }))
  const page = await login('admin')
  const provider = await management(page, 'providers', {
    name: 'Source', protocol: 'openai', endpoint, secret: randomBytes(16).toString('hex'), models: ['smoke-model', 'smoke-old'],
  })
  const route = await management(page, 'routes', {
    name: 'Group', slug: 'smoke', description: '', patterns: ['smoke-*'], candidates: [[provider.id, 'smoke-model'], [provider.id, 'smoke-old']],
  })
  const key = await management(page, 'keys', { name: 'Quota', models: ['smoke-model'], token_limit: 10000, secret })
  await management(page, 'users', { username: 'viewer', password, role: 'viewer' })
  await page.reload()
  await page.locator('.nav-item').first().waitFor()
  await edit(page, 'Providers', 'Channel name', 'Source', provider.id)
  await navigate(page, 'Providers')
  await button(page, 'Edit Source edited').click()
  const providerDialog = page.getByRole('dialog')
  const draftModel = 'smoke-unsaved-model'
  const modelInput = providerDialog.getByPlaceholder('Model ID')
  await modelInput.fill(draftModel)
  await providerDialog.getByRole('button', { name: 'Add model' }).click()
  const advancedOptions = providerDialog.locator('.provider-advanced-options')
  assert.equal(await advancedOptions.locator('.provider-advanced-option').count(), 0)
  assert.equal(await providerDialog.locator('.model-manager + .provider-advanced-options').count(), 1)
  await providerDialog.getByRole('button', { name: 'Advanced options', exact: true }).click()
  assert.equal(await advancedOptions.locator('.provider-advanced-option').count(), 3)
  await providerDialog.getByRole('switch', { name: 'Automatically sync model catalog' }).click()
  await providerDialog.getByText(draftModel, { exact: true }).waitFor()
  await providerDialog.getByRole('button', { name: 'Sync now' }).click()
  await providerDialog.getByText('smoke-model-v2', { exact: true }).waitFor()
  await providerDialog.getByText(draftModel, { exact: true }).waitFor()
  const syncedRoute = (await management(page, 'routes')).find((item) => item.id === route.id)
  assert(syncedRoute.candidates.some(([, model]) => model === 'smoke-model-v2'))
  assert(!syncedRoute.candidates.some(([, model]) => model === 'smoke-old'))
  await page.keyboard.press('Escape')
  await providerDialog.waitFor({ state: 'hidden' })
  console.log('Automatic model sync and matching-route candidate passed')
  await edit(page, 'Routing', 'Route name', 'Group', route.id)
  await checkManualRoute(page, provider.id, route.id)
  await edit(page, 'Keys', 'Key name', 'Quota', key.id)
  await checkViewer()
  await navigate(page, 'Overview')
  const meter = page.locator('.ov-quota-row').filter({ hasText: 'Quota edited' })
  await meter.getByText('100%', { exact: true }).waitFor()
  const inference = await fetch(base + '/v1/chat/completions', {
    method: 'POST', headers: { 'content-type': 'application/json', authorization: 'Bearer ' + secret },
    body: JSON.stringify({ model: 'smoke-model', max_tokens: 64, messages: [{ role: 'user', content: 'Hello' }] }),
  })
  assert.equal(inference.status, 200)
  assert.equal((await inference.json()).choices[0].message.content, 'Smoke response')
  await meter.getByText('99%', { exact: true }).waitFor()
  console.log('Quota refreshed after inference')
  const requestPage = await management(page, 'requests?page=1&page_size=8')
  const [request] = requestPage.items
  assert.equal(request.status, 'success')
  await navigate(page, 'Requests')
  await button(page, 'Request details ' + request.id).click()
  const details = page.getByRole('dialog')
  await details.getByText(request.id, { exact: true }).first().waitFor()
  await details.getByText('smoke-model', { exact: true }).first().waitFor()
  console.log('Opened real request details')
  await page.keyboard.press('Escape')
  await navigate(page, 'Audit')
  await page.locator('.table-pagination').waitFor()
  assert.deepEqual(errors, [])
} finally {
  await browser?.close()
  await vite?.close()
  if (gateway?.pid && gateway.exitCode === null && gateway.signalCode === null) {
    const exited = once(gateway, 'exit')
    gateway.kill()
    await exited
  }
  upstream.close()
  upstream.closeAllConnections()
  await rm(directory, { recursive: true, force: true, maxRetries: 3 })
}
