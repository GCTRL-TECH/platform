import { useState, type KeyboardEvent, type MouseEvent } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Pencil, Check, X } from 'lucide-react'
import { apiPatch } from '@/lib/api'
import type { PortalLicense } from '@/hooks/useAuth'

export const LICENSE_NAME_MAX_LENGTH = 60

interface MeCache {
  licenses: PortalLicense[]
}

function withName(list: PortalLicense[], id: string, name: string | null): PortalLicense[] {
  return list.map((l) => (l.id === id ? { ...l, name } : l))
}

/**
 * Shows the name the owner gave a license key and lets them change it in place.
 * Safe to render inside a <Link>: clicks and key presses never reach the link.
 */
export function EditableLicenseName({
  license,
  textClassName = 'text-sm font-medium text-white',
}: {
  license: PortalLicense
  textClassName?: string
}) {
  const queryClient = useQueryClient()
  const [editing, setEditing] = useState(false)
  const [draft, setDraft] = useState('')

  const mutation = useMutation({
    mutationFn: (name: string) =>
      apiPatch<{ id: string; name: string | null }>(`/v1/licenses/${license.id}`, { name }),
    onSuccess: (saved) => {
      queryClient.setQueryData<PortalLicense[]>(['licenses'], (old) =>
        old ? withName(old, saved.id, saved.name) : old)
      queryClient.setQueryData<MeCache>(['me'], (old) =>
        old ? { ...old, licenses: withName(old.licenses, saved.id, saved.name) } : old)
      void queryClient.invalidateQueries({ queryKey: ['licenses'] })
      void queryClient.invalidateQueries({ queryKey: ['me'] })
      setEditing(false)
    },
  })

  function keepFromLink(e: MouseEvent) {
    e.preventDefault()
    e.stopPropagation()
  }

  function startEditing(e: MouseEvent) {
    keepFromLink(e)
    mutation.reset()
    setDraft(license.name ?? '')
    setEditing(true)
  }

  function cancel() {
    mutation.reset()
    setEditing(false)
  }

  function save() {
    if (mutation.isPending) return
    if (draft.trim() === (license.name ?? '')) {
      setEditing(false)
      return
    }
    mutation.mutate(draft)
  }

  function onKeyDown(e: KeyboardEvent<HTMLInputElement>) {
    e.stopPropagation()
    if (e.key === 'Enter') {
      e.preventDefault()
      save()
    } else if (e.key === 'Escape') {
      cancel()
    }
  }

  if (!editing) {
    return (
      <span className="inline-flex items-center gap-1.5 min-w-0">
        {license.name
          ? <span className={`${textClassName} truncate`}>{license.name}</span>
          : <span className="text-sm text-slate-500 italic truncate">Unnamed license</span>}
        <button
          type="button"
          onClick={startEditing}
          className="p-1 rounded hover:bg-slate-700 text-slate-500 hover:text-slate-300 transition-colors shrink-0"
          title={license.name ? 'Rename license' : 'Name this license'}
          aria-label={license.name ? 'Rename license' : 'Name this license'}
        >
          <Pencil size={13} />
        </button>
      </span>
    )
  }

  return (
    // Not a <form>: inside a <Link> every click is cancelled so the link does not
    // navigate, and a cancelled click on a submit button would never submit.
    <span onClick={keepFromLink} className="flex flex-col gap-1 min-w-0">
      <span className="flex items-center gap-1.5">
        <input
          autoFocus
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={onKeyDown}
          maxLength={LICENSE_NAME_MAX_LENGTH}
          placeholder="e.g. Office server"
          aria-label="License name"
          className="input-field py-1 w-64 max-w-full"
        />
        <button
          type="button"
          onClick={(e) => { keepFromLink(e); save() }}
          disabled={mutation.isPending}
          className="p-1.5 rounded hover:bg-slate-700 text-emerald-400 disabled:opacity-50 transition-colors shrink-0"
          title="Save name"
          aria-label="Save name"
        >
          <Check size={14} />
        </button>
        <button
          type="button"
          onClick={(e) => { keepFromLink(e); cancel() }}
          className="p-1.5 rounded hover:bg-slate-700 text-slate-500 hover:text-slate-300 transition-colors shrink-0"
          title="Cancel"
          aria-label="Cancel"
        >
          <X size={14} />
        </button>
      </span>
      {mutation.isError && (
        <span className="text-xs text-red-400">Could not save the name. Try again.</span>
      )}
    </span>
  )
}
