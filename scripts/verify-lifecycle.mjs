// Exercise real process handoffs using disposable SQLite files and a loopback release source.
// Run from the project root after building the debug gateway and frontend/dist.
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { createHash, randomBytes } from 'node:crypto'
import { once } from 'node:events'
import { createReadStream } from 'node:fs'
import { appendFile, copyFile, cp, mkdir, mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'

const windows = process.platform === 'win32'
const suffix = windows ? '.exe' : ''
const binary = `sepia-gateway${suffix}`
const platform = `${({ win32: 'windows', darwin: 'macos', linux: 'linux' })[process.platform]}-${process.arch}`
const target = resolve(process.env.CARGO_TARGET_DIR || 'backend/target')
const root = await mkdtemp(join(tmpdir(), 'sepia-lifecycle-'))
const data = join(root, 'data')
const frontend = resolve('frontend/dist')
const token = () => randomBytes(24).toString('hex')
const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(SEPIA_|(?:https?|no|all)_proxy$)/i.test(key)))
let child, source, base, cookie

// Give the alternate binary a separate Cargo target name, so a failed test
// cannot overwrite the normal build. Only the local package needs recompiling.
async function buildRelease(version) {
  const src = join(root, 'source')
  await mkdir(src)
  for (const dir of ['src', 'migrations']) await cp(`backend/${dir}`, join(src, dir), { recursive: true })
  const manifest = (await readFile('backend/Cargo.toml', 'utf8'))
    .replace(/^version = ".*"/m, `version = "${version}"\nautobins = false`)
  await writeFile(join(src, 'Cargo.toml'), `${manifest}\n[[bin]]\nname = "sepia-lifecycle-next"\npath = "src/main.rs"\n`)
  const lock = (await readFile('backend/Cargo.lock', 'utf8')).replace(/name = "sepia-gateway"\r?\nversion = ".*"/, `name = "sepia-gateway"\nversion = "${version}"`)
  await writeFile(join(src, 'Cargo.lock'), lock)
  execFileSync('cargo', ['build', '--locked', '--manifest-path', join(src, 'Cargo.toml'), '--target-dir', target], { stdio: 'inherit' })
  const prefix = `sepia-${version}-${platform}`
  const stage = join(root, prefix)
  await mkdir(join(stage, 'bin'), { recursive: true })
  await copyFile(join(target, 'debug', `sepia-lifecycle-next${suffix}`), join(stage, 'bin', binary))
  await cp(frontend, join(stage, 'frontend/dist'), { recursive: true })
  await appendFile(join(stage, 'frontend/dist/index.html'), `\n<!-- staged ${version} -->`)
  const name = `${prefix}.tar.gz`
  execFileSync('tar', ['-czf', name, prefix], { cwd: root })
  const archive = join(root, name)
  const hash = createHash('sha256')
  for await (const block of createReadStream(archive)) hash.update(block)
  const digest = hash.digest('hex')
  const url = `http://127.0.0.1:${source.address().port}`
  source.on('request', (req, res) => {
    if (req.url === '/latest') {
      const assets = [name, `${name}.sha256`].map(file => ({ name: file, browser_download_url: `${url}/${file}` }))
      res.setHeader('content-type', 'application/json')
      res.end(JSON.stringify({ tag_name: `v${version}`, assets, html_url: url, body: 'Lifecycle test' }))
    } else if (req.url === `/${name}`) createReadStream(archive).pipe(res)
    else if (req.url === `/${name}.sha256`) res.end(`${digest}  ${name}\n`)
    else res.writeHead(404).end()
  })
}

async function api(path, body, status = 200) {
  const response = await fetch(`${base}/api/v1/${path}`, {
    method: body ? 'POST' : 'GET', signal: AbortSignal.timeout(20000),
    headers: { 'content-type': 'application/json', ...(cookie && { cookie }) },
    body: JSON.stringify(body),
  })
  assert.equal(response.status, status, `${path} returned ${response.status}`)
  if (path === 'auth/login') {
    cookie = response.headers.get('set-cookie')?.split(';')[0]
    assert.ok(cookie?.startsWith('sepia_session='))
  }
  if (status !== 401) return response.json()
}
async function bootstrap(secret) {
  cookie = undefined
  const account = { username: 'operator', password: token() }
  await api('auth/bootstrap', { ...account, token: secret })
  await api('auth/login', account)
}
async function waitFor(path, ready) {
  const deadline = Date.now() + 60000
  do {
    try {
      const value = await api(path)
      if (ready(value)) return value
    } catch (err) {
      if (!(err instanceof TypeError && err.cause)) throw err
    }
    await delay(150)
  } while (Date.now() < deadline)
  throw Error(`Timeout waiting for ${path.split('/')[0]}`)
}

try {
  await mkdir(data)
  await copyFile(join(target, 'debug', binary), join(root, binary))
  const portProbe = createServer().listen(0, '127.0.0.1')
  await once(portProbe, 'listening')
  const address = `127.0.0.1:${portProbe.address().port}`
  base = `http://${address}`
  source = createServer().listen(0, '127.0.0.1')
  await once(source, 'listening')
  portProbe.close()
  const initial = token()
  child = spawn(join(root, binary), [], { cwd: root, stdio: ['ignore', 'ignore', 'inherit'], env: {
    ...env, SEPIA_LISTEN: address, SEPIA_DATA_DIR: data, SEPIA_FRONTEND_DIR: frontend,
    SEPIA_MASTER_KEY: randomBytes(32).toString('base64'), SEPIA_BOOTSTRAP_TOKEN: initial,
    SEPIA_UPDATE_SOURCE: `http://127.0.0.1:${source.address().port}/latest`,
  } })
  await waitFor('auth/status', value => !value.initialized)
  await bootstrap(initial)
  const key = name => api('keys', { name, models: ['module'], secret: token() })
  await key('original')
  const prepared = await api('database/prepare', { kind: 'sqlite', url: 'sqlite://switched.db', mode: 'connect' })
  assert.ok(prepared.ready && prepared.needs_bootstrap && prepared.bootstrap_token)
  await api('database', { transition_id: prepared.transition_id, confirm: true, bootstrap_saved: true }, 202)
  const state = await waitFor(`database-transition/${prepared.transition_id}`, value => value.complete)
  assert.equal(state.phase, 'complete')
  assert.equal(state.rollback_attempted, false)
  await api('auth/session', undefined, 401)
  await bootstrap(prepared.bootstrap_token)
  assert.deepEqual(await api('keys'), [])
  assert.equal((await api('database')).source, 'configured')
  await stat(join(data, 'switched.db'))
  await stat(join(data, 'sepia.db'))
  console.log('Database switch passed, old session rejected and new database initialized')

  const { version } = await api('version')
  const [major, minor, patch] = version.split('-')[0].split('.')
  const next = `${major}.${minor}.${Number(patch) + 1}`
  await buildRelease(next)
  await key('persisted')
  assert.equal((await api('update/check')).latest_version, next)
  // The apply answers as soon as the download has started; the transfer,
  // the staging and the restart run on their own and are followed through
  // update/status until the new version answers.
  const applied = await api('update', {}, 202)
  assert.deepEqual(applied, { version: next, status: 'downloading' })
  const restarted = Date.now() + 60000
  for (;;) {
    try {
      const { phase, error } = await api('update/status')
      assert.notEqual(phase, 'failed', `update failed: ${error}`)
      if ((await api('version')).version === next) break
    } catch (err) {
      if (!(err instanceof TypeError && err.cause)) throw err
    }
    assert.ok(Date.now() < restarted, 'Timeout waiting for the restarted gateway')
    await delay(150)
  }
  assert.equal((await api('keys'))[0].name, 'persisted')
  assert.equal((await api('update/check')).update_available, false)
  assert.ok((await (await fetch(base)).text()).includes(`<!-- staged ${next} -->`))
  console.log(`Real update ${version} -> ${next} passed, session, data and staged frontend verified`)
} finally {
  source?.close()
  source?.closeAllConnections()
  if (child && child.exitCode === null && child.signalCode === null) {
    const stopped = once(child, 'exit')
    child.kill()
    await stopped
  }
  // Windows hands off to another PID. Only stop copies in this test's unique directory.
  if (windows) execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
    'Get-Process -Name sepia-gateway -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($env:TEST_ROOT, [StringComparison]::OrdinalIgnoreCase) } | Stop-Process -Force; exit 0'],
  { env: { ...env, TEST_ROOT: root + '\\' } })
  await rm(root, { recursive: true, force: true, maxRetries: 6 })
}
