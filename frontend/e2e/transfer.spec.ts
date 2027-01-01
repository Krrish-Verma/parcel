import { expect, test } from '@playwright/test'
import { readFile } from 'node:fs/promises'
import { CHUNK_SIZE } from '../src/protocol'

test('interrupted upload resumes from IndexedDB and the recipient can download', async ({ page }) => {
  const bytes = Buffer.alloc(3 * CHUNK_SIZE + 23, 31)
  const file = { name: 'parcel-fixture.bin', mimeType: 'application/octet-stream', buffer: bytes }
  let resolveCheckpoint: () => void = () => {}
  const checkpoint = new Promise<void>(resolve => { resolveCheckpoint = resolve })
  const seen: number[] = []
  let interrupt = true
  await page.route('**/api/transfers/*/chunks/*', async route => {
    const index = Number(route.request().url().split('/').pop())
    if (interrupt && index !== 0) {
      await route.abort()
      return
    }
    seen.push(index)
    await route.continue()
  })
  page.on('response', response => {
    if (response.status() === 204 && response.url().endsWith('/chunks/0')) resolveCheckpoint()
  })
  await page.goto('/')
  await page.getByLabel('Choose a file').setInputFiles(file)
  await page.getByRole('button', { name: 'Start upload' }).click()
  await checkpoint
  await page.reload()
  interrupt = false
  await page.getByRole('button', { name: /parcel-fixture.bin Resume/ }).click()
  await page.getByLabel('Choose a file').setInputFiles({ ...file, buffer: Buffer.alloc(bytes.length, 42) })
  await page.getByRole('button', { name: 'Resume upload' }).click()
  await expect(page.getByRole('alert')).toContainText('differs from the original')
  await page.getByLabel('Choose a file').setInputFiles(file)
  await page.getByRole('button', { name: 'Resume upload' }).click()
  const linkField = page.getByRole('textbox', { name: 'Share link' })
  await expect(linkField).toHaveValue(/\/s\/[a-f0-9]{64}$/)
  expect(seen.filter(index => index === 0)).toHaveLength(1)
  const link = await linkField.inputValue()
  const recipient = await page.context().newPage()
  await recipient.goto(link)
  await expect(recipient.getByRole('heading', { name: file.name })).toBeVisible()
  const event = recipient.waitForEvent('download')
  await recipient.getByRole('link', { name: 'Download file' }).click()
  const download = await event
  expect(download.suggestedFilename()).toBe(file.name)
  expect((await readFile((await download.path())!)).equals(bytes)).toBe(true)
  await page.getByRole('button', { name: 'Revoke link' }).click()
  await expect(page.getByRole('status')).toHaveText('Link revoked.')
  await recipient.reload()
  await expect(recipient.getByRole('heading', { name: 'Link unavailable' })).toBeVisible()
  await page.getByRole('button', { name: 'Create link' }).click()
  await expect(linkField).not.toHaveValue(link)
  page.on('dialog', dialog => dialog.accept())
  const regenerated = await linkField.inputValue()
  await page.getByRole('button', { name: 'Delete transfer' }).click()
  await expect(page.getByRole('status')).toHaveText('Transfer deleted.')
  const token = regenerated.split('/').pop()
  expect((await page.request.get(`/api/shares/${token}`)).status()).toBe(404)
})

test('sender stays within the viewport on mobile', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 780 })
  await page.goto('/')
  await expect(page.getByRole('heading', { name: 'Send a file' })).toBeVisible()
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth)
  expect(overflow).toBe(false)
})
