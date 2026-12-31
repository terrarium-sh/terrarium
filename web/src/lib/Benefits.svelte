<script lang="ts">
  import { resolve } from '$app/paths';
  import { Rotation } from '#lib/rotation.svelte.ts';
  import type { Snippet } from 'svelte';

  let { children }: { children: Snippet } = $props();

  type Line = { text: string; kind?: 'command' | 'key' | 'output' | 'denied'; prompt?: string; note?: string };
  type Benefit = { title: string; text: string; icon: string; screen: string; lines: Line[]; link: { label: string; href: string; arrow: string } };

  const CYCLE_MS = 7000;
  const TAPPED_DWELL_MS = 14000;

  const benefits: Benefit[] = [
    {
      title: 'A home for agents',
      text: 'Give each agent the access it needs. A research agent can read papers, query selected APIs and write reports to a shared folder. Its tools and files survive restarts.',
      icon: 'M3 11 12 4l9 7M5 9.5V20h14V9.5M10 20v-6h4v6',
      screen: 'agent',
      lines: [
        { kind: 'command', text: 'terra agent setup' },
        { kind: 'output', text: 'terra: build agent (~/agents) from scratch with this recipe? [y/N] y' },
        { kind: 'output', text: 'terra: agent (~/agents) is ready - `terra agent` boots it' },
        { kind: 'command', text: 'terra agent', note: '# the agent is the workload' },
        { text: '', note: '# Ctrl-\\ leaves the box running' },
        { kind: 'command', text: 'terra agent stop', note: '# its files stay' },
        { kind: 'command', text: 'terra agent', note: '# starts the agent again' }
      ],
      link: { label: 'Set one up', href: resolve('docs/usage/#a-terrarium-for-agents'), arrow: '→' }
    },
    {
      title: 'Coding in a box',
      text: 'Run Claude Code, Codex or your own tools inside a VM. Choose which package registries setup can reach and which project files the tool can read or edit.',
      icon: 'M3 4h18v16H3ZM7 9l3 3-3 3M12 15h5',
      screen: '~/projects',
      lines: [
        { kind: 'command', text: 'terra dev setup', note: '# installs Claude Code' },
        { kind: 'output', text: 'terra: build dev (~/projects) from scratch with this recipe? [y/N] y' },
        { kind: 'output', text: 'terra: dev (~/projects) is ready - `terra dev` boots it' },
        { kind: 'command', text: 'terra dev', note: '# Claude Code, in your project' },
        { text: '', note: '# only ./app is shared at /work' },
        { text: '', note: '# reaches only the hosts dev.yaml allows' }
      ],
      link: { label: 'Browse example recipes', href: 'https://github.com/terrarium-sh/terrarium_examples', arrow: '↗' }
    },
    {
      title: 'Choose what the box can reach',
      text: 'By default, a box has no shared host directories or external network access. Choose directories, destinations and ports separately for setup and the workload. Blocked requests appear in the host log.',
      icon: 'M5 11h14v10H5ZM8 11V7a4 4 0 0 1 8 0v4M12 15v2',
      screen: 'network',
      lines: [
        { kind: 'key', text: 'setup:' },
        { text: '  network:' },
        { text: '    allow:' },
        { text: '      - cdn.alpinelinux.org:443' },
        { text: '  run:' },
        { text: '    - apk add --no-cache git' },
        { kind: 'key', text: 'workload:' },
        { text: '  network:' },
        { text: '    allow:' },
        { text: '      - github.com:443' },
        { kind: 'command', text: 'terra dev setup && terra -d' },
        { kind: 'output', text: 'terra: build dev (~/app) from scratch with this recipe? [y/N] y' },
        { kind: 'command', text: 'terra exec -- wget -q --spider https://example.com' },
        { kind: 'output', text: "wget: bad address 'example.com'" },
        { kind: 'command', text: 'terra logs | grep egress' },
        { kind: 'denied', text: '… egress: blocked example.com - policy denied name lookup' }
      ],
      link: { label: 'Write network rules', href: resolve('docs/recipe/#network'), arrow: '→' }
    },
    {
      title: 'A real VM, devices in Wasm',
      text: 'Each box runs its own Linux kernel under hardware virtualization. Its virtual devices run in separate WebAssembly sandboxes inside the VM worker. The host OS restricts what that process can do.',
      icon: 'M12 3 2 8l10 5 10-5ZM2 12.5l10 5 10-5M2 17l10 5 10-5',
      screen: 'isolation',
      lines: [
        { text: 'your workload' },
        { text: '└─ guest Linux kernel', note: '   hardware VM' },
        { text: '   └─ virtio devices', note: '   one Wasm store each' },
        { text: '      └─ thin host API', note: '  scoped imports' },
        { text: '         └─ VM worker', note: '   OS sandbox' },
        { text: 'network → broker', note: '           its own sandbox' }
      ],
      link: { label: 'See every layer', href: '#isolation-heading', arrow: '↓' }
    },
    {
      title: 'One binary per platform',
      text: 'The Terra executable includes the Linux kernel, Alpine base system and VM components. You can use the same recipe on Linux, macOS on Apple silicon and Windows.',
      icon: 'M12 2 3 7v10l9 5 9-5V7ZM3 7l9 5 9-5M12 12v10',
      screen: 'install',
      lines: [
        { kind: 'command', text: 'curl -fsSL …/install.sh | sudo sh' },
        { kind: 'command', text: 'terra dev setup' },
        { kind: 'output', text: 'terra: build dev (~/app) from scratch with this recipe? [y/N] y' },
        { text: '' },
        { kind: 'key', text: 'Linux  ', note: ' KVM                    x86_64 · ARM64' },
        { kind: 'key', text: 'macOS  ', note: ' Hypervisor.framework   Apple silicon' },
        { kind: 'key', text: 'Windows', note: ' WHP                    x86_64 · ARM64' }
      ],
      link: { label: 'Install Terra', href: '#start', arrow: '→' }
    },
    {
      title: 'Built online, run offline',
      text: 'Install tools on a connected host and export the stopped box to one file. Import it on an air-gapped host with the same CPU architecture. The installed tools are ready to use offline.',
      icon: 'M12 3v11M7 9.5l5 5 5-5M4 15v5h16v-5',
      screen: 'air gap',
      lines: [
        { kind: 'command', prompt: 'online $', text: 'terra dev storage export dev.terra' },
        { kind: 'output', text: 'terra: wrote dev.terra' },
        { text: '', note: '# carry dev.terra and terra across' },
        { kind: 'command', prompt: 'offline $', text: 'terra dev storage import dev.terra' },
        { kind: 'output', text: 'terra: import this recipe into dev (~/app)? [y/N] y' },
        { kind: 'output', text: 'terra: imported into dev (~/app) - `terra dev` boots it' },
        { kind: 'command', prompt: 'offline $', text: 'terra dev' }
      ],
      link: { label: 'Carry one over', href: resolve('docs/usage/#air-gapped-machines'), arrow: '→' }
    }
  ];

  function opensInNewTab(href: string) {
    return href.startsWith('https://');
  }

  function buildNewTabAttributes(href: string) {
    return opensInNewTab(href) ? { target: '_blank', rel: 'noopener noreferrer' } : {};
  }

  const rotation = new Rotation(benefits.length, CYCLE_MS, TAPPED_DWELL_MS);
  const benefit = $derived(benefits[rotation.active]);
</script>

<section {@attach rotation.observeVisibility} {...rotation.holdWhileEngaged} class={['benefits-section', { 'is-animated': rotation.isAnimated }]} aria-label="Why Terrarium">
  <div class="benefits-intro">{@render children()}</div>
  <div class="benefit-showcase">
    <ol class="benefit-list">
      {#each benefits as item, index (item.title)}
        <li>
          <button
            type="button"
            class={{ active: rotation.active === index }}
            aria-pressed={rotation.active === index}
            onclick={() => rotation.select(index)}
            onfocus={() => (rotation.active = index)}
            onpointerenter={(event) => event.pointerType === 'mouse' && (rotation.active = index)}
          >
            <svg class="benefit-icon" viewBox="0 0 24 24" aria-hidden="true"><path d={item.icon} /></svg>
            <span>{item.title}<span class="sr-only">: {item.text}</span></span>
            {#if rotation.isCycling && rotation.active === index}{#key rotation.selectionCount}<span class="layer-progress" style:animation-duration="{rotation.dwellMs}ms"></span>{/key}{/if}
          </button>
        </li>
      {/each}
    </ol>
    <div class="benefit-detail">
      <div class="benefit-screen" aria-hidden="true">
        <div class="screen-bar"><span class="screen-dots"><i></i><i></i><i></i></span><span>{benefit.screen}</span></div>
        <pre><code>{#key rotation.active}{#each benefit.lines as line, index}<span class="screen-line" data-kind={line.kind} style:--i={index}>{#if line.kind === 'command'}<span class="screen-prompt">{line.prompt ?? '$'} </span>{/if}{line.text}{#if line.note}<span class="screen-note">{line.kind === 'command' ? '  ' : ''}{line.note}</span>{/if}</span>{/each}{/key}</code></pre>
      </div>
      <div class="benefit-description">
        {#each benefits as item, index (item.title)}
          <p class={['benefit-text', { active: rotation.active === index }]} inert={rotation.active !== index}>{item.text} <a href={item.link.href} {...buildNewTabAttributes(item.link.href)}>{item.link.label} <span aria-hidden="true">{item.link.arrow}</span>{#if opensInNewTab(item.link.href)}<span class="sr-only"> (opens in a new tab)</span>{/if}</a></p>
        {/each}
      </div>
    </div>
  </div>
  <div class="showcase-caption">
    <span>Illustrative recipes & CLI sessions</span>
    {#if rotation.canAnimate}
      <button class="iso-motion-toggle" type="button" onclick={() => (rotation.isPaused = !rotation.isPaused)}>{rotation.isPaused ? 'Resume examples' : 'Pause examples'}</button>
    {/if}
  </div>
  <noscript>
    <div class="benefits-static">
      {#each benefits.slice(1) as item}
        <div><h3>{item.title}</h3><p>{item.text} <a href={item.link.href} {...buildNewTabAttributes(item.link.href)}>{item.link.label} <span aria-hidden="true">{item.link.arrow}</span>{#if opensInNewTab(item.link.href)}<span class="sr-only"> (opens in a new tab)</span>{/if}</a></p></div>
      {/each}
    </div>
  </noscript>
</section>
