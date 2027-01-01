import { useEffect, useRef, useState, type DragEvent } from 'react'
import { createRoot } from 'react-dom/client'
import { expiration, fileSize, type Session, type Status } from './protocol'
import { forgetSession, listSessions, saveSession } from './sessions'
import { exclusive, fingerprint, ownerHeaders, request, RequestError, sendMissing } from './transfer'
import './style.css'

interface Details { filename: string; size: number; expires: number }
type Phase = 'idle' | 'preparing' | 'uploading' | 'verifying' | 'paused'
const phaseText = {
  idle: '',
  preparing: 'Preparing file',
  uploading: 'Uploading verified chunks',
  verifying: 'Checking server checkpoints',
  paused: 'Transfer paused',
}
const friendly = (error: unknown) => error instanceof TypeError
  ? 'Could not reach Parcel. Check your connection and try again.'
  : error instanceof Error ? error.message : 'Something went wrong.'

function Recipient({ token }: { token: string }) {
  const [details, setDetails] = useState<Details>()
  const [error, setError] = useState('')
  useEffect(() => {
    const controller = new AbortController()
    request(`/shares/${token}`, { signal: controller.signal })
      .then(response => response.json())
      .then(setDetails)
      .catch(error => { if (!controller.signal.aborted) setError(friendly(error)) })
    return () => controller.abort()
  }, [token])
  return <section className="recipient panel" aria-labelledby="recipient-title">
    <p className="eyebrow">File delivery</p>
    <h1 id="recipient-title">{details ? details.filename : error ? 'Link unavailable' : 'Opening parcel…'}</h1>
    {error && <p role="alert">{error}</p>}
    {details && <>
      <p>{fileSize(details.size)} <span aria-hidden="true">·</span> Expires {expiration(details.expires)}</p>
      <a className="primary" href={`/api/shares/${token}/download`}>Download file <span aria-hidden="true">↓</span></a>
    </>}
    {error && <a href="/">Send a file with Parcel</a>}
  </section>
}

function Sender() {
  const [sessions, setSessions] = useState<Session[]>([])
  const [selected, setSelected] = useState<Session>()
  const [file, setFile] = useState<File>()
  const [hours, setHours] = useState(24)
  const [maxFile, setMaxFile] = useState<number>()
  const [phase, setPhase] = useState<Phase>('idle')
  const [bytes, setBytes] = useState(0)
  const [error, setError] = useState('')
  const [notice, setNotice] = useState('')
  const [dragging, setDragging] = useState(false)
  const [working, setWorking] = useState(false)
  const input = useRef<HTMLInputElement>(null)
  const controller = useRef<AbortController>(null)
  const busy = phase === 'preparing' || phase === 'uploading' || phase === 'verifying'
  const locked = busy || working

  useEffect(() => {
    const config = new AbortController()
    request('/config', { signal: config.signal }).then(response => response.json())
      .then(limits => setMaxFile(limits.max_file_bytes)).catch(() => {})
    listSessions().then(records => setSessions(records.filter(record => record.expires * 1000 > Date.now())))
      .catch(() => setNotice('Browser storage is unavailable. Enable it to save transfer progress.'))
    return () => { config.abort(); controller.current?.abort() }
  }, [])

  function selectFile(files: FileList | null) {
    if (!files || locked) return
    if (files.length !== 1) {
      setError('Choose one file per transfer.')
      return
    }
    if (maxFile !== undefined && files[0].size > maxFile) {
      setError(`This deployment allows files up to ${fileSize(maxFile)}.`)
      return
    }
    setFile(files[0])
    setPhase('idle')
    setBytes(0)
    setError('')
  }

  function onDrop(event: DragEvent) {
    event.preventDefault()
    setDragging(false)
    selectFile(event.dataTransfer.files)
  }

  function remember(session: Session) {
    setSelected(session)
    setSessions(previous => [session, ...previous.filter(record => record.id !== session.id)])
    return saveSession(session)
  }

  function openSession(session?: Session) {
    setSelected(session)
    setFile(undefined)
    if (input.current) input.current.value = ''
    setPhase('idle')
    setBytes(0)
    setError('')
    setNotice('')
  }

  async function issueLink(session: Session, signal?: AbortSignal) {
    const response = await request(`/transfers/${session.id}/share`, {
      method: 'POST', headers: ownerHeaders(session), signal,
    })
    const { token } = await response.json() as { token: string }
    await remember({ ...session, link: `${location.origin}/s/${token}` })
  }

  async function start() {
    if (!file || locked) return
    const current = new AbortController()
    controller.current = current
    const { signal } = current
    setError('')
    setNotice('')
    setPhase('preparing')
    setBytes(0)
    try {
      const { hashes, contentId } = await fingerprint(file, signal, setBytes)
      let session = selected
      let status: Status
      if (session) {
        if (session.contentId !== contentId) throw new Error('This file differs from the original. Choose the original file to resume.')
        status = await request(`/transfers/${session.id}`, { headers: ownerHeaders(session), signal })
          .then(response => response.json())
        if (status.content_id !== contentId) throw new Error('Server checkpoints belong to another file.')
      } else {
        await listSessions()
        const response = await request('/transfers', {
          method: 'POST', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ filename: file.name, size: file.size, hashes, hours }), signal,
        })
        const created = await response.json() as Status & { owner_token: string }
        status = created
        session = { id: created.id, owner: created.owner_token, filename: file.name,
          size: file.size, contentId, expires: created.expires }
        await remember(session)
      }
      const transfer = session
      await exclusive(transfer.id, async () => {
        setPhase('uploading')
        await sendMissing(file, transfer, status, signal, setBytes)
        signal.throwIfAborted()
        setPhase('verifying')
        await issueLink(transfer, signal)
      })
      setPhase('idle')
      setFile(undefined)
      if (input.current) input.current.value = ''
    } catch (error) {
      setPhase('paused')
      if (!signal.aborted) setError(friendly(error))
    } finally {
      controller.current = null
    }
  }

  async function manage(action: 'revoke' | 'rotate' | 'delete') {
    if (!selected || locked) return
    const session = selected
    setWorking(true)
    setError('')
    setNotice('')
    try {
      await exclusive(session.id, async () => {
        if (action === 'rotate') {
          await issueLink(session)
          setNotice('New link created.')
          return
        }
        const path = `/transfers/${session.id}${action === 'revoke' ? '/share' : ''}`
        await request(path, { method: 'DELETE', headers: ownerHeaders(session) }).catch(error => {
          if (!(action === 'delete' && error instanceof RequestError && error.status === 404)) throw error
        })
        if (action === 'revoke') {
          await remember({ ...session, link: '' })
          setNotice('Link revoked.')
        } else {
          await forgetSession(session.id)
          setSessions(previous => previous.filter(record => record.id !== session.id))
          openSession()
          setNotice('Transfer deleted.')
        }
      })
    } catch (error) { setError(friendly(error)) }
    finally { setWorking(false) }
  }

  async function copy() {
    if (!selected?.link) return
    try {
      await navigator.clipboard.writeText(selected.link)
      setNotice('Link copied.')
    } catch {
      setNotice('Select the link to copy it.')
      document.getElementById('share-link')?.focus()
    }
  }

  const ready = selected?.link !== undefined
  const percent = file?.size ? Math.floor(bytes / file.size * 100) : 0
  return <div className="layout">
    <section className="intro" aria-labelledby="headline">
      <p className="eyebrow"><span /> Resumable file sharing</p>
      <h1 id="headline">Send it.<br />Pick up where<br />you <em>left off.</em></h1>
      <p className="intro-copy">Share a large file with one expiring link. If the connection drops, Parcel keeps every verified piece so you can continue.</p>
      <div className="feature-line"><span aria-hidden="true">✓</span> No account needed to download</div>
    </section>
    <section className="panel sender" aria-labelledby="sender-title">
      <div className="panel-heading">
        <h2 id="sender-title">{ready ? 'Share your file' : selected ? 'Resume a transfer' : 'Send a file'}</h2>
        {selected && <button type="button" className="text-button" disabled={locked} onClick={() => openSession()}>New transfer</button>}
      </div>
      {selected && <div className="selected-file">
        <strong>{selected.filename}</strong>
        <span>{fileSize(selected.size)} · Expires {expiration(selected.expires)}</span>
      </div>}
      {ready ? <>
        {selected?.link ? <>
          <label className="field-label" htmlFor="share-link">Share link</label>
          <div className="share-row">
            <input id="share-link" value={selected.link} readOnly onFocus={event => event.target.select()} />
            <button className="primary" onClick={copy}>Copy link</button>
          </div>
        </> : <p className="hint">Sharing is paused. Create a new link to let recipients download this file.</p>}
        <div className="actions">
          <button className="secondary" disabled={locked} onClick={() => void manage('rotate')}>{selected?.link ? 'Regenerate link' : 'Create link'}</button>
          {selected?.link && <button className="secondary" disabled={locked} onClick={() => void manage('revoke')}>Revoke link</button>}
        </div>
      </> : <>
        <div className={`dropzone${dragging ? ' dragging' : ''}${locked ? ' disabled' : ''}`}
          onDragOver={event => { event.preventDefault(); if (!locked) setDragging(true) }}
          onDragLeave={() => setDragging(false)} onDrop={onDrop}>
          <span className="upload-icon" aria-hidden="true">↑</span>
          <strong>{file?.name || (selected ? 'Reselect the original file' : 'Drop a file here')}</strong>
          <span>{file ? fileSize(file.size) : maxFile === undefined ? 'One file per transfer' : `Up to ${fileSize(maxFile)}`}</span>
          <button type="button" className="secondary" disabled={locked} onClick={() => input.current?.click()}>
            {file ? 'Change file' : 'Choose file'}
          </button>
          <input ref={input} type="file" aria-label="Choose a file" hidden onChange={event => selectFile(event.target.files)} />
        </div>
        {!selected && <label className="expiry">Link expires after
          <select value={hours} onChange={event => setHours(Number(event.target.value))} disabled={locked}>
            <option value={1}>1 hour</option><option value={24}>24 hours</option><option value={72}>72 hours</option>
          </select>
        </label>}
        {phase !== 'idle' && <div className="progress">
          <div><span role="status">{phaseText[phase]}</span><span>{percent}%</span></div>
          <progress aria-label={phaseText[phase]} value={percent} max={100} />
          {phase === 'uploading' && <small>{fileSize(bytes)} confirmed</small>}
        </div>}
        {busy ? <button className="primary block" disabled={phase === 'verifying'} onClick={() => controller.current?.abort()}>Pause transfer</button>
          : <button className="primary block" disabled={!file || working} onClick={() => void start()}>{selected ? 'Resume upload' : 'Start upload'} <span aria-hidden="true">↗</span></button>}
      </>}
      {error && <p className="error" role="alert">{error}</p>}
      {notice && <p className="hint" role="status">{notice}</p>}
      {selected && <button className="danger" disabled={locked} onClick={() => {
        if (window.confirm('Delete this transfer and revoke its link?')) void manage('delete')
      }}>Delete transfer</button>}
      {sessions.some(session => session.id !== selected?.id) && <div className="saved">
        <h3>Saved on this browser</h3>
        {sessions.filter(session => session.id !== selected?.id).map(session =>
          <button key={session.id} disabled={locked} title={session.filename} onClick={() => openSession(session)}>
            <span>{session.filename}</span><span>{session.link === undefined ? 'Resume' : 'Manage'} ↗</span>
          </button>)}
      </div>}
    </section>
  </div>
}

function App() {
  const match = /^\/s\/([0-9a-f]{64})\/?$/.exec(location.pathname)
  return <div className="shell">
    <header className="site-header">
      <a className="brand" href="/"><img src="/parcel-mark.svg" alt="" /> Parcel</a>
      <a className="source" href="https://github.com/Krrish-Verma/parcel" rel="noreferrer">Source <span aria-hidden="true">↗</span></a>
    </header>
    <main>{match ? <Recipient token={match[1]} /> : location.pathname.startsWith('/s/')
      ? <section className="recipient panel"><h1>Link unavailable</h1><a href="/">Send a file with Parcel</a></section>
      : <Sender />}</main>
    <footer><span>Parcel</span><span>Self-hosted file transfer</span></footer>
  </div>
}

createRoot(document.getElementById('root')!).render(<App />)
