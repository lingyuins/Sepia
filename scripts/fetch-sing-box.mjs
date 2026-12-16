// Fixed upstream checksum for the executable used by the real tunnel CI tests.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
const root = await mkdtemp(join(tmpdir(), 'sepia-sing-box-'))
try {
  assert.equal(process.platform, 'linux', 'the pinned sing-box asset is for Linux CI only')
  assert.equal(process.arch, 'x64', 'the pinned sing-box asset is for amd64 CI only')
  const file = 'sing-box-1.14.7-linux-amd64.tar.gz'
  const response = await fetch(`https://github.com/SagerNet/sing-box/releases/download/v1.14.7/${file}`, { signal: AbortSignal.timeout(120000) })
  assert.ok(response.ok, `sing-box download returned ${response.status}`)
  const bytes = Buffer.from(await response.arrayBuffer())
  assert.equal(createHash('sha256').update(bytes).digest('hex'), 'f75e976ec0159c7d4734708d66247303a3f5c923614aa37c5764bfd82e57b97a')
  const archive = join(root, file)
  await writeFile(archive, bytes)
  execFileSync('tar', ['-xzf', archive, '-C', root])
  const outputDirectory = resolve(process.env.RUNNER_TEMP || tmpdir())
  await mkdir(outputDirectory, { recursive: true })
  const output = join(outputDirectory, 'sing-box')
  await writeFile(output, await readFile(join(root, 'sing-box-1.14.7-linux-amd64/sing-box')), { mode: 0o755 })
  execFileSync(output, ['version'], { stdio: 'inherit' })
} finally {
  await rm(root, { recursive: true, force: true })
}
