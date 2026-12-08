import { defineComponent as dc, h, type FunctionalComponent as FC } from 'vue'
import { useRouter } from 'vue-router'
import { Dropdown, Doption, Modal } from '@arco-design/web-vue'
import type { DshInstance } from '@/api/types'

type O<K extends string, V = string> = Partial<Record<K, V>>
export type MenuItem = {
  icon: string
  label: string
  run: () => unknown
} & O<'disabled' | 'danger', boolean>
const F: Record<string, string> = {
  play: '<path d="M5.6 3.4 12.6 8l-7 4.6z"/>',
  stop: '<rect x="4.5" y="4.5" width="7" height="7" rx="1.6"/>',
}
const P: Record<string, string> = JSON.parse(
  '{"instances":"<rect x=\\"1.75\\" y=\\"2.75\\" width=\\"12.5\\" height=\\"10.5\\" rx=\\"2.5\\"/><path d=\\"M4.75 6.25h6.5M4.75 9.75h4\\"/>","host":"<rect x=\\"2.25\\" y=\\"2.75\\" width=\\"11.5\\" height=\\"4.4\\" rx=\\"1.4\\"/><rect x=\\"2.25\\" y=\\"8.85\\" width=\\"11.5\\" height=\\"4.4\\" rx=\\"1.4\\"/><path d=\\"M4.6 4.95h.01M4.6 11.05h.01\\"/>","settings":"<path d=\\"M2.5 5h11M2.5 11h11\\"/><circle cx=\\"6\\" cy=\\"5\\" r=\\"1.75\\"/><circle cx=\\"10.5\\" cy=\\"11\\" r=\\"1.75\\"/>","external":"<path d=\\"M6.75 3.5H3.5a1.25 1.25 0 0 0-1.25 1.25v7.5A1.25 1.25 0 0 0 3.5 13.5h7.5a1.25 1.25 0 0 0 1.25-1.25V9\\"/><path d=\\"M9.75 2.5h3.75v3.75M13.3 2.7 7.6 8.4\\"/>","copy":"<rect x=\\"5.75\\" y=\\"5.75\\" width=\\"7.5\\" height=\\"7.5\\" rx=\\"1.75\\"/><path d=\\"M10.25 5.75v-2A1.5 1.5 0 0 0 8.75 2.25H4A1.5 1.5 0 0 0 2.5 3.75V9A1.5 1.5 0 0 0 4 10.5h1.75\\"/>","plus":"<path d=\\"M8 3.5v9M3.5 8h9\\"/>","trash":"<path d=\\"M2.5 4.5h11M6 4.5V3.4a.9.9 0 0 1 .9-.9h2.2a.9.9 0 0 1 .9.9V4.5\\"/><path d=\\"M4.1 4.5l.55 8.1a1 1 0 0 0 1 .9h4.7a1 1 0 0 0 1-.9l.55-8.1\\"/>","folder":"<path d=\\"M1.75 4.5A1.75 1.75 0 0 1 3.5 2.75h2.35l1.6 1.75h4.95A1.75 1.75 0 0 1 14.15 6.25v5A1.75 1.75 0 0 1 12.4 13H3.5a1.75 1.75 0 0 1-1.75-1.75z\\"/>","terminal":"<rect x=\\"1.75\\" y=\\"2.75\\" width=\\"12.5\\" height=\\"10.5\\" rx=\\"2.2\\"/><path d=\\"M4.6 6.4 6.6 8.25l-2 1.85M8.6 9.9h3\\"/>","log":"<path d=\\"M9.75 1.75H4.5A1.25 1.25 0 0 0 3.25 3v10a1.25 1.25 0 0 0 1.25 1.25h7A1.25 1.25 0 0 0 12.75 13V4.75z\\"/><path d=\\"M9.75 1.75V4.75h3M5.9 8.6h4.2M5.9 11h2.6\\"/>","restart":"<path d=\\"M2.9 6.4A5.25 5.25 0 1 1 2.75 8\\"/><path d=\\"M2.5 2.75v3.5h3.5\\"/><path d=\\"M13.1 9.6a5.25 5.25 0 0 1-5.1 3.65\\"/>","chevron-down":"<path d=\\"M4 6.4 8 10.4l4-4\\"/>","chevron-right":"<path d=\\"M6 4l4 4-4 4\\"/>","search":"<circle cx=\\"7\\" cy=\\"7\\" r=\\"4.25\\"/><path d=\\"M10.2 10.2 14 14\\"/>","check":"<path d=\\"M3.5 8.4 6.4 11.3 12.5 5.2\\"/>","close":"<path d=\\"M4 4l8 8M12 4l-8 8\\"/>","download":"<path d=\\"M8 2.5v7.25M4.9 7.15 8 10.25l3.1-3.1M2.9 13.25h10.2\\"/>","refresh":"<path d=\\"M13.25 8A5.25 5.25 0 1 1 8 2.75c1.7 0 3.2.8 4.15 2.05\\"/><path d=\\"M13.4 2.6v3.3h-3.3\\"/>","alert":"<path d=\\"M8 2.75 14.2 13H1.8z\\"/><path d=\\"M8 6.5v3.1M8 11.4h.01\\"/>","profile":"<circle cx=\\"8\\" cy=\\"5.75\\" r=\\"2.75\\"/><path d=\\"M2.9 13.4a5.4 5.4 0 0 1 10.2 0\\"/>","database":"<ellipse cx=\\"8\\" cy=\\"3.9\\" rx=\\"5.25\\" ry=\\"1.9\\"/><path d=\\"M2.75 3.9v8.2c0 1.05 2.35 1.9 5.25 1.9s5.25-.85 5.25-1.9V3.9\\"/><path d=\\"M2.75 8c0 1.05 2.35 1.9 5.25 1.9S13.25 9.05 13.25 8\\"/>","more":"<circle cx=\\"3.5\\" cy=\\"8\\" r=\\".9\\" fill=\\"currentColor\\" stroke=\\"none\\"/><circle cx=\\"8\\" cy=\\"8\\" r=\\".9\\" fill=\\"currentColor\\" stroke=\\"none\\"/><circle cx=\\"12.5\\" cy=\\"8\\" r=\\".9\\" fill=\\"currentColor\\" stroke=\\"none\\"/>","arrow-left":"<path d=\\"M13 8H3.4M7.4 3.6 3 8l4.4 4.4\\"/>"}',
)
const K = JSON.parse(
  '{"b":{"p":"btn--primary","q":"bq","d":"btn--danger","ds":"bds","g":"bg","r":"br"},"e":{"instance":"instances","version":"download","data":"database","machine":"host","search":"search"},"s":{"running":["运行中","run"],"starting":["启动中","busy",true],"stopped":["已停止","idle"],"exited":["已退出","danger"],"unreachable":["主机不可达","warn"],"ok":["正常","run"],"warn":["需注意","warn"],"error":["异常","danger"],"idle":["未就绪","idle"]}}',
)
const SVG = {
  viewBox: '0 0 16 16',
  stroke: 'currentColor',
  'stroke-linecap': 'round',
  'stroke-linejoin': 'round',
  'aria-hidden': 'true',
}
const on = (v: unknown) => v === '' || !!v
const e = (t: any, c: any, ch?: any, p?: any) => h(t, { class: c, ...p }, ch)
const d = (c: any, ch?: any, p?: any) => e('div', c, ch, p)
const sp = (c: any, ch?: any, p?: any) => e('span', c, ch, p)
const bt = (c: any, ch: any, onClick?: any, p?: any) =>
  e('button', c, ch, { onClick, ...p })
const ic = (name: string, size?: number, c?: any) =>
  e(I, c, null, { name, size })
const ui = <P, E extends Record<string, any> = {}>(
  ps: string,
  fn: (p: any, ctx: any) => any,
  emits?: string[],
) => Object.assign(fn, { props: ps.split(' '), emits }) as unknown as FC<P, E>

export const I = ui<{ name: string; size?: number }>('name size', (p) => {
  const [f, s] = [p.name in F, p.size ?? 13]
  return h('svg', {
    ...SVG,
    width: s,
    height: s,
    fill: f ? 'currentColor' : 'none',
    'stroke-width': f ? 0 : 1.5,
    innerHTML: F[p.name] ?? P[p.name],
  })
})
export const B = ui<
  O<'ic'> &
    O<'s' | 'spin', boolean> & {
      v?: 'p' | 'q' | 'd' | 'ds' | 'g' | 'r'
      sz?: number
      off?: unknown
    }
>('v s ic sz off spin', (p, { slots }) =>
  bt(
    ['btn', p.v && K.b[p.v], on(p.s) && 'bs'],
    [p.ic && ic(p.ic, p.sz, on(p.spin) && 'is-spinning'), slots.default?.()],
    undefined,
    { disabled: on(p.off) },
  ),
)
export const C = ui<
  { items: readonly (readonly [string, string])[]; cur: string; item?: string },
  { pick: [id: string] }
>(
  'items cur item',
  (p, { emit }) =>
    d(
      'pill',
      p.items.map(([k, l]: [string, string]) =>
        bt(
          ['pill-i', p.item ?? 'chip', p.cur === k && 'is-active'],
          l,
          () => emit('pick', k),
          { key: k },
        ),
      ),
    ),
  ['pick'],
)
export const S = ui<{ t?: string; raw?: boolean; cls?: string }>(
  't raw cls',
  (p, { slots }) =>
    e('section', 'section', [
      d('section-head', [
        sp('section-title', p.t),
        slots.actions && d('section-actions', slots.actions()),
      ]),
      on(p.raw) ? slots.default?.() : d(['surface', p.cls], slots.default?.()),
    ]),
)
export const R = ui<{ l?: string; val?: boolean }>('l val', (p, { slots }) =>
  d('field-row', [
    sp('field-label', p.l),
    on(p.val) ? d('field-value', slots.default?.()) : slots.default?.(),
  ]),
)
export const M = ui<{ items: MenuItem[]; title?: string; size?: number }>(
  'items title size',
  (p) =>
    h(
      Dropdown,
      { trigger: 'click', position: 'br', hideOnSelect: true },
      {
        default: () =>
          bt(
            'icon-btn',
            [ic('more', p.size ?? 15)],
            (ev: Event) => ev.stopPropagation(),
            { title: p.title ?? '更多' },
          ),
        content: () =>
          p.items.map((x: MenuItem) =>
            h(
              Doption,
              {
                key: x.label,
                disabled: x.disabled,
                onClick: () => !x.disabled && x.run(),
              },
              () =>
                sp(x.danger ? 'menu-danger' : 'inline', [ic(x.icon), x.label]),
            ),
          ),
      },
    ),
)
export const N = ui<
  O<'t' | 'm' | 'b' | 'ic'> &
    O<'off' | 'bb' | 'p', boolean> & { k: 'warn' | 'danger' | 'ok' | 'info' },
  { act: [] }
>(
  'k ic t m b off bb p',
  (p, { slots, emit }) => {
    const bb = on(p.bb)
    const ab = () =>
      h(
        B,
        {
          v: on(p.p) ? 'p' : 'q',
          s: true,
          class: bb && 'mt-12',
          off: on(p.off),
          onClick: () => emit('act'),
        },
        () => p.b,
      )
    return d(
      ['notice', `notice--${p.k}`],
      [
        p.ic && ic(p.ic, 14),
        d('notice-body', [
          p.t && d('notice-title', p.t),
          p.m && h('div', p.m),
          slots.body?.(),
          p.b && bb && ab(),
        ]),
        p.b && !bb && ab(),
        slots.default?.(),
      ],
    )
  },
  ['act'],
)
export const E = ui<O<'ic' | 'd' | 'b'> & { t: string }, { act: [] }>(
  'ic t d b',
  (p, { slots, emit }) =>
    d('empty', [
      sp('empty-glyph', [ic(K.e[p.ic ?? 'instance'] ?? 'instances', 22)]),
      e('p', 'empty-title', p.t),
      p.d && e('p', 'empty-text', p.d),
      (slots.default || p.b) &&
        d('empty-actions', [
          p.b && h(B, { v: 'p', onClick: () => emit('act') }, () => p.b),
          slots.default?.(),
        ]),
    ]),
  ['act'],
)
export const St = ui<
  O<'label' | 'title'> & { state: string; dotOnly?: boolean }
>('state label title dotOnly', (p) => {
  const [lbl, tone, pulse] = K.s[p.state] ?? [p.state, 'idle']
  const [text, dot] = [p.label ?? lbl, on(p.dotOnly)]
  return sp(
    ['status-badge', `is-${tone}`],
    [sp(['status-dot', pulse && 'is-pulse']), !dot && text],
    {
      title: p.title ?? (dot ? text : undefined),
      role: dot ? 'img' : undefined,
      'aria-label': dot ? text : undefined,
    },
  )
})
export const H = dc({
  props: {
    title: { type: String, required: true },
    backTo: String,
    backLabel: String,
  },
  setup(p, { slots }) {
    const r = useRouter()
    return () =>
      e('header', 'page-head', [
        d('page-head-main', [
          p.backTo !== undefined &&
            bt('page-back', [ic('arrow-left'), p.backLabel ?? '返回'], () =>
              p.backTo ? r.push(p.backTo) : r.back(),
            ),
          e('h1', 'page-title', p.title),
        ]),
        d('page-actions', slots.actions?.()),
      ])
  },
})
export const PP = ui<
  { visible: boolean; instance: DshInstance | null; profiles: string[] },
  { 'update:visible': [v: boolean]; pick: [p: string] }
>(
  'visible instance profiles',
  (p, { emit }) => {
    const off = () => emit('update:visible', false)
    return h(
      Modal,
      {
        visible: p.visible,
        width: '400px',
        title: `用哪个配置启动「${p.instance?.name ?? ''}」？`,
        'onUpdate:visible': (v: boolean) => emit('update:visible', v),
      },
      {
        default: () => [
          e(
            'p',
            'muted sm mb-14',
            '这个实例还没有默认配置。选择这次启动使用的 Profile；之后可以在实例设置里固定默认值。',
            { style: 'margin-top:0' },
          ),
          d(
            'picker-list',
            p.profiles.map((x: string) =>
              bt(
                'picker-item',
                [sp('mono', x)],
                () => (emit('pick', x), off()),
                { key: x },
              ),
            ),
          ),
        ],
        footer: () => h(B, { v: 'q', onClick: off }, () => '取消'),
      },
    )
  },
  ['update:visible', 'pick'],
)
