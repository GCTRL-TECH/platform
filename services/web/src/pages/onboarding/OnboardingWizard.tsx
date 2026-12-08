import { withBase, appOrigin } from '@/lib/basePath'
import { useState, useEffect, useCallback } from 'react'
import { useNavigate } from 'react-router-dom'
import {
  Zap,
  Upload,
  Database,
  MessageSquare,
  ChevronRight,
  Check,
  Plug,
  Globe,
  ArrowRight,
  Brain,
  Server,
  Loader2,
  KeyRound,
  Copy,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { copyToClipboard } from '@/lib/clipboard'
import { api } from '@/lib/api'
import { useAuth } from '@/hooks/useAuth'

// The agent connection is deliberately the LAST step — the wizard's climax is
// "your knowledge graph is live, now plug your agent into it", not a mid-flow
// chore. 'chat' was folded into the final step's completion actions.
const STEPS = [
  { id: 'welcome', title: 'Welcome', icon: Zap },
  { id: 'model', title: 'Connect AI', icon: Brain },
  { id: 'license', title: 'Activate', icon: KeyRound },
  { id: 'source', title: 'Add a Source', icon: Upload },
  { id: 'extract', title: 'First Extraction', icon: Database },
  { id: 'connect', title: 'Connect Agent', icon: Plug },
]

type StepId = 'welcome' | 'model' | 'license' | 'source' | 'extract' | 'connect'

export default function OnboardingWizard() {
  const navigate = useNavigate()
  const { user } = useAuth()
  const [currentStep, setCurrentStep] = useState<StepId>(() => {
    // Resume where the user left off instead of resetting to 'welcome'.
    const valid: StepId[] = ['welcome', 'model', 'license', 'source', 'extract', 'connect']
    const saved = localStorage.getItem('onboarding_step')
    // Migration: 'chat' (removed final step) → its successor 'connect'.
    if (saved === 'chat') return 'connect'
    return saved && valid.includes(saved as StepId) ? (saved as StepId) : 'welcome'
  })
  // Persist progress so a refresh or a quick detour keeps the user's place.
  useEffect(() => {
    try { localStorage.setItem('onboarding_step', currentStep) } catch { /* ignore */ }
  }, [currentStep])
  const [sampleText, setSampleText] = useState(
    'GCTRL is a structured data platform for AI. It extracts knowledge from documents, merges graphs, and lets you talk to your data with GDPR-compliant RAG.'
  )
  const [extracting, setExtracting] = useState(false)
  const [extracted, setExtracted] = useState(false)
  const [_jobId, setJobId] = useState<string | null>(null)

  // ── License activation (step 3) ──────────────────────────────────────
  const [licenseKey, setLicenseKey] = useState('')
  const [activating, setActivating] = useState(false)
  const [activated, setActivated] = useState(false)
  const [activateError, setActivateError] = useState('')

  // ── Full-access token + MCP (final step) ─────────────────────────────
  const [generatingToken, setGeneratingToken] = useState(false)
  const [agentToken, setAgentToken] = useState('')
  const [tokenError, setTokenError] = useState('')
  const [copied, setCopied] = useState('')

  const mcpConfig = JSON.stringify({
    mcpServers: {
      gctrl: {
        type: 'http',
        url: `${appOrigin()}/api/agent/mcp`,
        headers: { Authorization: `ApiKey ${agentToken || '<your-token>'}` },
      },
    },
  }, null, 2)

  // Pi-agent drop-in for agent frameworks (Paperclip, OpenClaw, Hermes …):
  // the framework talks to the harness endpoints directly — no MCP client
  // needed. skill.md is the agent-facing instruction sheet served by the API.
  const harnessSnippet = [
    `GCTRL_API_URL=${appOrigin()}/api`,
    `GCTRL_API_TOKEN=${agentToken || '<your-token>'}`,
    '',
    `# Invoke tools directly (access-controlled by the token):`,
    `#   POST ${appOrigin()}/api/agent/tools/<tool>`,
    `#   Header: Authorization: ApiKey <token>`,
  ].join('\n')

  function copy(text: string, what: string) {
    void copyToClipboard(text)
    setCopied(what)
    setTimeout(() => setCopied(''), 2000)
  }

  async function copySkillMd() {
    try {
      const { data } = await api.get('/agent/skill.md', { responseType: 'text' })
      await copyToClipboard(typeof data === 'string' ? data : String(data))
      setCopied('skill')
      setTimeout(() => setCopied(''), 2000)
    } catch { /* non-fatal */ }
  }

  async function handleActivate() {
    if (!licenseKey.trim()) return
    setActivating(true)
    setActivateError('')
    try {
      const { data } = await api.post('/setup/activate', { license_key: licenseKey.trim() })
      if (data?.ok === false) {
        setActivateError(data.error ?? 'Activation failed — check the key.')
      } else {
        setActivated(true)
        try { localStorage.setItem('gctrl_activated', 'true') } catch { /* ignore */ }
      }
    } catch {
      setActivateError('Activation failed — check the key and that the license agent is running.')
    } finally {
      setActivating(false)
    }
  }

  async function handleGenerateToken() {
    setGeneratingToken(true)
    setTokenError('')
    try {
      const { data } = await api.post('/users/api-keys', {
        name: 'Full Access (MCP)',
        maxClearanceRank: 1000,
        kbScoped: false,
      })
      setAgentToken(data.key as string)
    } catch {
      setTokenError('Could not create token.')
    } finally {
      setGeneratingToken(false)
    }
  }

  // ── LLM connection gate ──────────────────────────────────────────────
  // GCTRL is agent-first: the user must connect at least one LLM provider
  // before continuing past the "Connect AI" step.
  const [llmConnected, setLlmConnected] = useState<boolean | null>(null)
  const [checkingLlm, setCheckingLlm] = useState(false)
  const [connectingOllama, setConnectingOllama] = useState(false)

  const checkLlm = useCallback(async () => {
    setCheckingLlm(true)
    try {
      // Connected if any provider reports connected, OR any model is returned.
      const [provRes, modelRes] = await Promise.allSettled([
        api.get('/llm/providers'),
        api.get('/llm/models'),
      ])
      let connected = false
      if (provRes.status === 'fulfilled') {
        const providers = (provRes.value.data?.providers ?? []) as Array<{ connected?: boolean }>
        connected = providers.some((p) => p.connected)
      }
      if (!connected && modelRes.status === 'fulfilled') {
        const models = (modelRes.value.data?.models ?? []) as Array<{ available?: boolean }>
        connected = models.some((m) => m.available !== false)
      }
      setLlmConnected(connected)
    } catch {
      setLlmConnected(false)
    } finally {
      setCheckingLlm(false)
    }
  }, [])

  // Re-check whenever the model step regains focus (e.g. returning from
  // Settings) and on initial mount of that step.
  useEffect(() => {
    if (currentStep !== 'model') return
    void checkLlm()
    const onFocus = () => { void checkLlm() }
    window.addEventListener('focus', onFocus)
    return () => window.removeEventListener('focus', onFocus)
  }, [currentStep, checkLlm])

  async function handleUseOllama() {
    setConnectingOllama(true)
    try {
      await api.put('/llm/providers', { provider: 'ollama' })
      await checkLlm()
    } catch {
      setLlmConnected(false)
    } finally {
      setConnectingOllama(false)
    }
  }

  const stepIndex = STEPS.findIndex((s) => s.id === currentStep)

  // Furthest step the user has ever reached — completed bullets stay clickable
  // so the user can move back and forth freely; steps beyond it stay locked
  // (their gates, e.g. the LLM check, haven't been passed yet).
  const [maxReached, setMaxReached] = useState<number>(() => {
    const saved = parseInt(localStorage.getItem('onboarding_max_step') ?? '', 10)
    return Number.isFinite(saved) ? Math.min(Math.max(saved, 0), STEPS.length - 1) : 0
  })
  useEffect(() => {
    if (stepIndex > maxReached) {
      setMaxReached(stepIndex)
      try { localStorage.setItem('onboarding_max_step', String(stepIndex)) } catch { /* ignore */ }
    }
  }, [stepIndex, maxReached])

  async function handleExtract() {
    setExtracting(true)
    try {
      const { data } = await api.post('/kex/extract', { text: sampleText, discoveryMode: 'discover' })
      setJobId(data.jobId)
      setExtracted(true)
    } catch { /* ignore */ }
    finally { setExtracting(false) }
  }

  function handleComplete() {
    // Mark onboarding as done in localStorage
    localStorage.setItem('onboarding_complete', 'true')
    localStorage.removeItem('onboarding_step')
    localStorage.removeItem('onboarding_max_step')
    navigate('/dashboard')
  }

  function handleSkip() {
    // User opted out of the guided tour. Honor that — they can re-launch it any
    // time via the "Setup guide" button on the dashboard.
    localStorage.setItem('onboarding_complete', 'true')
    localStorage.setItem('onboarding_skipped', 'true')
    localStorage.removeItem('onboarding_step')
    localStorage.removeItem('onboarding_max_step')
    navigate('/dashboard')
  }

  return (
    <div className="flex min-h-screen items-center justify-center bg-slate-950 p-6">
      <div className="w-full max-w-2xl">
        {/* Skip link (top-right) */}
        <div className="mb-4 flex justify-end">
          <button
            onClick={handleSkip}
            className="text-xs text-slate-500 hover:text-slate-300 transition-colors"
            type="button"
          >
            Skip onboarding →
          </button>
        </div>

        {/* Progress — every step up to the furthest one reached is clickable,
            so the user can move back and forth between completed steps. */}
        <div className="mb-8 flex items-center justify-center gap-2">
          {STEPS.map((step, i) => {
            const reachable = i <= maxReached
            return (
              <div key={step.id} className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => { if (reachable) setCurrentStep(step.id as StepId) }}
                  disabled={!reachable}
                  title={reachable ? step.title : `${step.title} — complete the previous steps first`}
                  aria-label={`Step ${i + 1}: ${step.title}`}
                  aria-current={i === stepIndex ? 'step' : undefined}
                  className={cn(
                    'flex h-8 w-8 items-center justify-center rounded-full text-xs font-medium transition-all',
                    i < stepIndex ? 'bg-emerald-500 text-white' :
                    i === stepIndex ? 'bg-indigo-500 text-white' :
                    reachable ? 'bg-slate-800 text-indigo-300 ring-1 ring-indigo-500/40' :
                    'bg-slate-800 text-slate-500',
                    reachable && i !== stepIndex && 'cursor-pointer hover:ring-2 hover:ring-indigo-400/60 hover:scale-105',
                    !reachable && 'cursor-not-allowed'
                  )}
                >
                  {i < stepIndex ? <Check size={14} /> : i + 1}
                </button>
                {i < STEPS.length - 1 && (
                  <div className={cn('h-0.5 w-8', i < stepIndex ? 'bg-emerald-500' : 'bg-slate-800')} />
                )}
              </div>
            )
          })}
        </div>

        {/* Step content */}
        <div className="rounded-2xl border border-slate-800 bg-slate-900/80 p-8 backdrop-blur-xl shadow-2xl">

          {/* ── Welcome ────────────────────────────────── */}
          {currentStep === 'welcome' && (
            <div className="text-center space-y-6">
              <div className="mx-auto flex h-16 w-16 items-center justify-center rounded-2xl bg-indigo-500/10">
                <Zap size={32} className="text-indigo-400" />
              </div>
              <div>
                <h1 className="text-2xl font-bold text-slate-100">Welcome to GCTRL{user?.name ? `, ${user.name}` : ''}!</h1>
                <p className="mt-2 text-sm text-slate-400">
                  GCTRL is installed. Here's the quick path to a working, agent-ready knowledge graph — about 5 minutes.
                </p>
              </div>
              {/* Quick Start roadmap — mirrors gctrl.tech/docs/quickstart */}
              <div className="space-y-2 text-left">
                {[
                  { n: 1, label: 'Connect an AI model', desc: 'Cloud, or local Ollama — run it natively for GPU speed.' },
                  { n: 2, label: 'Register & activate your license', desc: 'Grab a key at gctrl.tech, then activate it here.' },
                  { n: 3, label: 'Ingest a source & build the graph', desc: 'Upload a PDF or paste text — KEX extracts entities & relations.' },
                  { n: 4, label: 'Connect your agent', desc: 'Access token + MCP config for Claude Code, Codex, Cursor — or drop the Pi agent into your framework.' },
                  { n: 5, label: 'Talk to your data', desc: 'Grounded, local RAG over your knowledge graph.' },
                ].map((s) => (
                  <div key={s.n} className="flex items-start gap-3 rounded-xl border border-slate-800 bg-slate-900/50 p-3">
                    <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-indigo-500/15 text-xs font-semibold text-indigo-300">{s.n}</span>
                    <div>
                      <p className="text-sm font-medium text-slate-200">{s.label}</p>
                      <p className="text-[11px] text-slate-500">{s.desc}</p>
                    </div>
                  </div>
                ))}
              </div>
              <a
                href="https://gctrl.tech/docs/quickstart"
                target="_blank"
                rel="noreferrer"
                className="inline-block text-xs text-indigo-400 hover:text-indigo-300"
              >
                Full Quick Start guide ↗
              </a>
              <button onClick={() => setCurrentStep('model')} className="btn-primary mx-auto">
                Get Started <ArrowRight size={14} />
              </button>
            </div>
          )}

          {/* ── Connect AI Model ───────────────────────── */}
          {currentStep === 'model' && (
            <div className="space-y-6">
              <div className="text-center">
                <div className="mx-auto flex h-16 w-16 items-center justify-center rounded-2xl bg-indigo-500/10">
                  <Brain size={32} className="text-indigo-400" />
                </div>
                <h2 className="mt-4 text-xl font-bold text-slate-100">Connect Your AI Model</h2>
                <p className="mx-auto mt-2 max-w-md text-sm text-slate-400">
                  GCTRL runs on an LLM — connect one to use extraction chat, Talk-to-Graph,
                  and the in-app agent. Pick a cloud provider or run locally with Ollama.
                </p>
              </div>

              <div className="space-y-3">
                <button
                  onClick={() => {
                    // Open settings in a NEW TAB so the wizard never unmounts.
                    // When the user returns to this tab, the LLM gate re-checks
                    // on window focus and unlocks Continue automatically.
                    window.open(withBase('/settings?tab=models'), '_blank', 'noopener,noreferrer')
                  }}
                  className="btn-primary w-full justify-center"
                >
                  <Brain size={14} /> Open AI Model settings
                </button>

                <button
                  onClick={() => void handleUseOllama()}
                  disabled={connectingOllama}
                  className="flex w-full items-center justify-center gap-2 rounded-lg border border-slate-700 bg-slate-800 py-2.5 text-sm font-medium text-slate-300 transition-colors hover:bg-slate-700 disabled:opacity-50"
                >
                  {connectingOllama ? <Loader2 size={14} className="animate-spin" /> : <Server size={14} />}
                  Use local Ollama
                </button>
                <p className="text-center text-[11px] text-slate-500">
                  Settings open in a new tab — set up your model there, then come back here and we’ll
                  detect it automatically. You can pick the embedding / extraction / wiki models and
                  install the recommended local ones (e.g. nomic-embed-text) with one click.
                </p>
                <p className="flex items-center justify-center gap-1.5 text-center text-[11px] text-amber-400/80">
                  <Zap size={11} /> For GPU speed, run Ollama <strong>natively</strong> and point GCTRL at it in Settings → Infrastructure (Docker Ollama is CPU-only).
                </p>
              </div>

              {/* Connection status / gate hint */}
              <div className="flex items-center justify-center gap-2 text-xs">
                {checkingLlm ? (
                  <span className="flex items-center gap-1.5 text-slate-500">
                    <Loader2 size={12} className="animate-spin" /> Checking connection…
                  </span>
                ) : llmConnected ? (
                  <span className="flex items-center gap-1.5 text-emerald-400">
                    <Check size={12} /> AI model connected
                  </span>
                ) : (
                  <span className="text-slate-500">No model connected yet</span>
                )}
              </div>

              <div className="flex items-center justify-between pt-2">
                <button onClick={() => setCurrentStep('welcome')} className="text-xs text-slate-500 hover:text-slate-300">Back</button>
                <div className="flex items-center gap-4">
                  <button
                    onClick={handleSkip}
                    className="text-xs text-slate-500 hover:text-slate-300"
                  >
                    Skip for now
                  </button>
                  <button
                    onClick={() => setCurrentStep('license')}
                    disabled={!llmConnected}
                    className="btn-primary disabled:opacity-40 disabled:cursor-not-allowed"
                  >
                    Continue <ArrowRight size={14} />
                  </button>
                </div>
              </div>
            </div>
          )}

          {/* ── License activation ─────────────────────── */}
          {currentStep === 'license' && (
            <div className="space-y-6">
              <div className="text-center">
                <div className="mx-auto flex h-16 w-16 items-center justify-center rounded-2xl bg-indigo-500/10">
                  <KeyRound size={32} className="text-indigo-400" />
                </div>
                <h2 className="mt-4 text-xl font-bold text-slate-100">Activate Your License</h2>
                <p className="mx-auto mt-2 max-w-md text-sm text-slate-400">
                  Register at <a href="https://gctrl.tech" target="_blank" rel="noreferrer" className="text-indigo-400 hover:text-indigo-300">gctrl.tech</a> to get your license key, then paste it here.
                  Activation is hardware-bound and unlocks the tuned resolution profile — your data never leaves the machine.
                </p>
              </div>

              {activated ? (
                <div className="rounded-xl border border-emerald-500/20 bg-emerald-500/5 p-4 text-center">
                  <Check size={24} className="mx-auto text-emerald-400" />
                  <p className="mt-2 text-sm font-medium text-emerald-300">License activated</p>
                </div>
              ) : (
                <div className="space-y-2">
                  <div className="flex gap-2">
                    <input
                      value={licenseKey}
                      onChange={(e) => setLicenseKey(e.target.value)}
                      placeholder="GCTRL-XXXX-XXXX-XXXX-XXXX-XXXX"
                      className="flex-1 rounded-lg border border-slate-700 bg-slate-800 px-3 py-2.5 text-sm font-mono text-slate-200 placeholder-slate-600 focus:border-indigo-500 focus:outline-none"
                    />
                    <button
                      onClick={() => void handleActivate()}
                      disabled={activating || !licenseKey.trim()}
                      className="btn-primary disabled:opacity-50"
                    >
                      {activating ? <Loader2 size={14} className="animate-spin" /> : 'Activate'}
                    </button>
                  </div>
                  {activateError && <p className="text-[11px] text-red-400">{activateError}</p>}
                  <p className="text-[11px] text-slate-500">
                    No key yet? You can skip — the platform runs on safe generic defaults until activated.
                  </p>
                </div>
              )}

              <div className="flex items-center justify-between pt-2">
                <button onClick={() => setCurrentStep('model')} className="text-xs text-slate-500 hover:text-slate-300">Back</button>
                <div className="flex items-center gap-4">
                  <button onClick={() => setCurrentStep('source')} className="text-xs text-slate-500 hover:text-slate-300">Skip for now</button>
                  <button onClick={() => setCurrentStep('source')} className="btn-primary">
                    Continue <ArrowRight size={14} />
                  </button>
                </div>
              </div>
            </div>
          )}

          {/* ── Connect an agent (final step: token + MCP + Pi drop-in) ── */}
          {currentStep === 'connect' && (
            <div className="space-y-6">
              <div className="text-center">
                <div className="mx-auto flex h-16 w-16 items-center justify-center rounded-2xl bg-indigo-500/10">
                  <Plug size={32} className="text-indigo-400" />
                </div>
                <h2 className="mt-4 text-xl font-bold text-slate-100">Last Step: Connect Your Agent</h2>
                <p className="mx-auto mt-2 max-w-md text-sm text-slate-400">
                  Your knowledge graph is building. Now give your AI agent access to it —
                  Claude Code, Codex, Cursor, or any agent framework. One access token, durable
                  access-controlled memory.
                </p>
              </div>

              {!agentToken ? (
                <button
                  onClick={() => void handleGenerateToken()}
                  disabled={generatingToken}
                  className="btn-primary w-full justify-center disabled:opacity-50"
                >
                  {generatingToken ? <Loader2 size={14} className="animate-spin" /> : <KeyRound size={14} />}
                  Generate full-access token
                </button>
              ) : (
                <div className="space-y-4">
                  <div>
                    <p className="mb-1 text-[11px] text-slate-500">Your token (shown once — copy it now):</p>
                    <div className="flex gap-2">
                      <code className="flex-1 truncate rounded-lg border border-slate-700 bg-slate-950 px-3 py-2 font-mono text-xs text-cyan-300">{agentToken}</code>
                      <button onClick={() => copy(agentToken, 'token')} className="rounded-lg border border-slate-700 bg-slate-800 px-3 text-slate-300 hover:bg-slate-700">
                        {copied === 'token' ? <Check size={14} className="text-emerald-400" /> : <Copy size={14} />}
                      </button>
                    </div>
                  </div>

                  {/* Option A — MCP clients */}
                  <div>
                    <p className="mb-1 text-[11px] font-medium text-slate-300">
                      Option A — MCP config <span className="font-normal text-slate-500">(Claude Code, Codex, Cursor — paste into <code>.mcp.json</code>):</span>
                    </p>
                    <div className="relative">
                      <pre className="overflow-x-auto rounded-lg border border-slate-800 bg-slate-950 p-3 text-[11px] leading-relaxed text-slate-300"><code>{mcpConfig}</code></pre>
                      <button onClick={() => copy(mcpConfig, 'config')} className="absolute right-2 top-2 rounded border border-slate-700 bg-slate-800 px-2 py-1 text-[10px] text-slate-300 hover:bg-slate-700">
                        {copied === 'config' ? 'Copied' : 'Copy'}
                      </button>
                    </div>
                  </div>

                  {/* Option B — Pi agent drop-in for agent frameworks */}
                  <div>
                    <p className="mb-1 text-[11px] font-medium text-slate-300">
                      Option B — drop the GCTRL Pi agent into your framework <span className="font-normal text-slate-500">(Paperclip, OpenClaw, Hermes …):</span>
                    </p>
                    <div className="relative">
                      <pre className="overflow-x-auto rounded-lg border border-slate-800 bg-slate-950 p-3 text-[11px] leading-relaxed text-slate-300"><code>{harnessSnippet}</code></pre>
                      <button onClick={() => copy(harnessSnippet, 'harness')} className="absolute right-2 top-2 rounded border border-slate-700 bg-slate-800 px-2 py-1 text-[10px] text-slate-300 hover:bg-slate-700">
                        {copied === 'harness' ? 'Copied' : 'Copy'}
                      </button>
                    </div>
                    <button
                      onClick={() => void copySkillMd()}
                      className="mt-2 flex items-center gap-1.5 text-[11px] text-indigo-400 hover:text-indigo-300"
                      type="button"
                    >
                      {copied === 'skill' ? <Check size={12} className="text-emerald-400" /> : <Copy size={12} />}
                      Copy skill.md — the agent-facing instructions; paste it into your framework's skill / system prompt
                    </button>
                  </div>

                  <p className="text-[11px] text-amber-400/80">
                    For a remote agent, enable the MCP-over-HTTP gateway in Settings → Agent — it's reachable via the same origin as the app, no extra port to open.
                    You can create more (scoped) tokens any time under Settings → Connect an Agent.
                  </p>
                </div>
              )}
              {tokenError && <p className="text-[11px] text-red-400">{tokenError}</p>}

              {/* Completion */}
              <div className="space-y-3 border-t border-slate-800 pt-5">
                <button onClick={() => { handleComplete(); navigate('/chat') }} className="btn-primary w-full justify-center">
                  <MessageSquare size={14} /> Finish — Talk to Your Data
                </button>
                <button onClick={handleComplete} className="w-full rounded-lg border border-slate-700 bg-slate-800 py-2.5 text-sm font-medium text-slate-300 hover:bg-slate-700 transition-colors">
                  Finish — Go to Dashboard
                </button>
              </div>

              <div className="flex items-center justify-between pt-1">
                <button onClick={() => setCurrentStep('extract')} className="text-xs text-slate-500 hover:text-slate-300">Back</button>
                <span className="text-[11px] text-slate-600">You can revisit this any time: Settings → Connect an Agent.</span>
              </div>
            </div>
          )}

          {/* ── Source ─────────────────────────────────── */}
          {currentStep === 'source' && (
            <div className="space-y-6">
              <div>
                <h2 className="text-xl font-bold text-slate-100">Choose Your First Source</h2>
                <p className="mt-1 text-sm text-slate-400">Where does your knowledge live?</p>
              </div>
              <div className="grid grid-cols-2 gap-3">
                {[
                  { icon: Upload, label: 'Upload Files', desc: 'PDF, DOCX, XLSX, images...', action: () => { setCurrentStep('extract') } },
                  { icon: Globe, label: 'Paste Text', desc: 'Quick start with any text', action: () => { setCurrentStep('extract') } },
                  { icon: Plug, label: 'Google Drive', desc: 'Connect your workspace', action: () => { window.open(withBase('/settings?tab=integrations'), '_blank', 'noopener,noreferrer') } },
                  { icon: Globe, label: 'Crawl Website', desc: 'Extract from any URL', action: () => { setCurrentStep('extract') } },
                ].map((opt) => (
                  <button key={opt.label} onClick={opt.action}
                    className="flex items-center gap-3 rounded-xl border border-slate-800 bg-slate-900/50 p-4 text-left hover:border-slate-700 hover:bg-slate-800/60 transition-all">
                    <opt.icon size={20} className="text-slate-400" />
                    <div>
                      <p className="text-sm font-medium text-slate-200">{opt.label}</p>
                      <p className="text-[10px] text-slate-500">{opt.desc}</p>
                    </div>
                    <ChevronRight size={14} className="ml-auto text-slate-600" />
                  </button>
                ))}
              </div>
              <div className="flex justify-between pt-2">
                <button onClick={() => setCurrentStep('license')} className="text-xs text-slate-500 hover:text-slate-300">Back</button>
                <button onClick={() => setCurrentStep('extract')} className="text-xs text-indigo-400 hover:text-indigo-300">Skip — use sample text</button>
              </div>
            </div>
          )}

          {/* ── Extract ───────────────────────────────── */}
          {currentStep === 'extract' && (
            <div className="space-y-6">
              <div>
                <h2 className="text-xl font-bold text-slate-100">Your First Extraction</h2>
                <p className="mt-1 text-sm text-slate-400">
                  {extracted
                    ? 'Extraction submitted! Entities are being discovered and a knowledge graph is being built.'
                    : 'Edit the text below or paste your own, then hit Extract.'}
                </p>
              </div>
              {!extracted ? (
                <>
                  <textarea
                    value={sampleText}
                    onChange={(e) => setSampleText(e.target.value)}
                    rows={5}
                    className="w-full rounded-xl border border-slate-700 bg-slate-800 px-4 py-3 text-sm text-slate-200 placeholder-slate-500 focus:border-indigo-500 focus:outline-none resize-none"
                    placeholder="Paste any text here..."
                  />
                  <button onClick={() => void handleExtract()} disabled={extracting || !sampleText.trim()} className="btn-primary w-full justify-center">
                    {extracting ? 'Extracting...' : <><Zap size={14} /> Extract Knowledge</>}
                  </button>
                </>
              ) : (
                <div className="rounded-xl border border-emerald-500/20 bg-emerald-500/5 p-4 text-center">
                  <Check size={24} className="mx-auto text-emerald-400" />
                  <p className="mt-2 text-sm font-medium text-emerald-300">Knowledge extraction started!</p>
                  <p className="mt-1 text-xs text-slate-500">Entities are being discovered. This takes a few seconds.</p>
                </div>
              )}
              <div className="flex justify-between pt-2">
                <button onClick={() => setCurrentStep('source')} className="text-xs text-slate-500 hover:text-slate-300">Back</button>
                <button onClick={() => setCurrentStep('connect')} className="text-xs text-indigo-400 hover:text-indigo-300">
                  {extracted ? 'Continue' : 'Skip'}
                </button>
              </div>
            </div>
          )}

        </div>
      </div>
    </div>
  )
}

