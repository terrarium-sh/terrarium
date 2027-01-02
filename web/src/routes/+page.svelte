<script lang="ts">
  import { asset, resolve } from '$app/paths';
  import { releaseTag } from '#lib/generated/version.json';
  import { onMount, untrack } from 'svelte';
  import CopyButton from '#lib/CopyButton.svelte';
  import Benefits from '#lib/Benefits.svelte';
  import IsolationLayers from '#lib/IsolationLayers.svelte';
  import PageMeta from '#lib/PageMeta.svelte';
  import { page } from '$app/state';

  let isClient = $state(false);
  let linuxInstallCode = $state<HTMLElement>();
  let windowsInstallCode = $state<HTMLElement>();
  let setupCode = $state<HTMLElement>();
  let recipeCode = $state<HTMLElement>();
  let canShareFirstViewport = $state(false);
  const sections = [
    { id: 'intro', label: 'Overview' },
    { id: 'benefits', label: 'Your tools' },
    { id: 'isolation', label: 'Isolation' },
    { id: 'start', label: 'Get started' },
    { id: 'explore', label: 'Explore' }
  ];
  const visibleSections = $derived(sections.filter(section => !canShareFirstViewport || section.id !== 'benefits'));
  let activeSectionId = $state('intro');
  const activeSectionIndex = $derived(Math.max(0, visibleSections.findIndex(section => section.id === activeSectionId)));
  const previousSection = $derived(visibleSections[activeSectionIndex - 1]);
  const nextSection = $derived(visibleSections[activeSectionIndex + 1]);

  function updateActiveSection() {
    const headerHeight = document.querySelector('.site-header')?.getBoundingClientRect().height ?? 0;
    let currentSectionId = visibleSections[0].id;
    for (const section of visibleSections) {
      const element = document.getElementById(section.id);
      if (element && element.getBoundingClientRect().top <= headerHeight + 2) currentSectionId = section.id;
    }
    activeSectionId = currentSectionId;
  }

  function navigateToSection(id: string) {
    document.getElementById(id)?.scrollIntoView({ block: 'start', behavior: 'auto' });
  }

  $effect(updateActiveSection);

  function fitOpening(opening: HTMLElement) {
    const header = document.querySelector<HTMLElement>('.site-header');
    const openingSections = opening.querySelectorAll<HTMLElement>('section');

    function updateFit() {
      document.documentElement.style.setProperty('--home-header-height', `${header?.getBoundingClientRect().height ?? 0}px`);
      const availableHeight = parseFloat(getComputedStyle(opening).minHeight);
      const contentHeight = Array.from(openingSections).reduce((height, section) => height + section.getBoundingClientRect().height, 0);
      canShareFirstViewport = Math.ceil(contentHeight) <= availableHeight;
      untrack(updateActiveSection);
    }

    const observer = new ResizeObserver(updateFit);
    if (header) observer.observe(header);
    for (const section of openingSections) observer.observe(section);
    window.addEventListener('resize', updateFit);
    updateFit();
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', updateFit);
      document.documentElement.style.removeProperty('--home-header-height');
    };
  }

  onMount(() => {
    isClient = true;
    window.addEventListener('scroll', updateActiveSection, { passive: true });
    return () => window.removeEventListener('scroll', updateActiveSection);
  });
</script>

<PageMeta title="Terrarium — room to work" description="Run agents and their tools in lightweight Linux VMs. Choose which host files and networks they can access. For Linux, macOS on Apple silicon and Windows." />
<svelte:head>
  {@html `<script type="application/ld+json">${JSON.stringify({ '@context': 'https://schema.org', '@type': 'WebSite', name: 'Terrarium', url: page.url.origin + page.url.pathname })}</script>`}
</svelte:head>

<div id="intro" class={['home-opening', { 'is-combined': canShareFirstViewport }]} {@attach fitOpening}>
<div class="home-screen">
<section class="hero" aria-labelledby="hero-heading">
  <h1 id="hero-heading">Give your agent<br />room to <em>work.</em></h1>
  <p class="lead">Persistent Linux VMs for agents and their tools. One binary, with only the host files and network access you allow.</p>
  <div class="actions">
    <a class="primary-link" href="#start">Get started <span aria-hidden="true">→</span></a>
    <a class="text-link" href={resolve('docs/usage/')}>Read the guide <span aria-hidden="true">↗</span></a>
  </div>
  <p class="hero-platforms">Linux · macOS on Apple silicon · Windows</p>
  <figure class="hero-art">
    <img src={asset('logo.svg')} width="969" height="914" fetchpriority="high" alt="A frog and dragonfly among ferns and a yellow flower, inside a glass terrarium." />
  </figure>
</section>
</div>

<div id="benefits" class="home-screen">
<Benefits>
  <h2>Your tools. Your rules.</h2>
</Benefits>
</div>
</div>

<div id="isolation" class="home-screen">
<IsolationLayers />
</div>

<div id="start" class="home-screen">
<section class="start-section" aria-labelledby="start-heading">
  <div class="start-intro">
    <p class="eyebrow">From a recipe to a running box</p>
    <h2 id="start-heading">Make a little room.</h2>
    <p class="section-description">Install Terra, write a short recipe, and step inside your own Linux VM.</p>
    {#if releaseTag}<p class="release-note">Current release <a target="_blank" rel="noopener noreferrer" href={`https://github.com/terrarium-sh/terrarium/releases/tag/${releaseTag}`}>{releaseTag}</a></p>{/if}
  </div>
  <div class="setup-install">
    <h3 class="step-heading"><span>01</span> Install Terra</h3>
    <div id="install-commands">
      <p class="code-label">Linux &amp; macOS on Apple silicon · Terminal</p>
      <div class="copyable-block"><pre><code bind:this={linuxInstallCode}>curl -fsSL https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.sh | sudo sh</code></pre><CopyButton text={() => linuxInstallCode?.textContent?.trimEnd() ?? ''} label="Copy Linux and macOS install command" /></div>
      <p class="code-label">Windows · PowerShell</p>
      <div class="copyable-block"><pre><code bind:this={windowsInstallCode}>irm https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.ps1 | iex</code></pre><CopyButton text={() => windowsInstallCode?.textContent?.trimEnd() ?? ''} label="Copy Windows install command" /></div>
      <p class="small muted">After installing on Windows, open a new terminal so <code>terra</code> is on your PATH.</p>
    </div>
    <p class="small muted">Linux needs KVM. Windows needs Windows Hypervisor Platform. <a href={resolve('docs/usage/#installation-options')}>Installation details <span aria-hidden="true">↗</span></a></p>
  </div>
  <div class="setup-recipe">
    <h3 class="step-heading"><span>02</span> Give it a recipe</h3>
    <p>Save this as <code>dev.yaml</code> in a new directory.</p>
    <div class="recipe-preview">
      <div class="code-heading"><span class="status-dot" aria-hidden="true"></span><span>dev.yaml</span><span class="muted">your box, your rules</span></div>
      <div class="copyable-block"><pre><code bind:this={recipeCode}><span class="code-key">hw:</span>
  cpus: 2
  mem_mib: 1024

<span class="code-key">setup:</span>
  network:
    allow: [cdn.alpinelinux.org:443]
  run:
    - apk add --no-cache git

<span class="code-key">workload:</span>
  network:
    allow: [github.com:443]</code></pre><CopyButton text={() => recipeCode?.textContent?.trimEnd() ?? ''} label="Copy dev.yaml recipe" /></div>
      <p>Setup installs Git from Alpine. When you start the box, its shell can reach GitHub over HTTPS. The <a href={resolve('docs/recipe/#network')}>network rules</a> apply separately to each phase. No host directories are shared.</p>
    </div>
    <a class="recipe-link" href="https://github.com/terrarium-sh/terrarium_examples" target="_blank" rel="noopener noreferrer">Find a recipe for your project <span aria-hidden="true">↗</span></a>
  </div>
  <div class="setup-run">
    <h3 class="step-heading"><span>03</span> Step inside</h3>
    <p>Run these commands from the directory containing <code>dev.yaml</code>. Review the recipe when prompted.</p>
    <div class="copyable-block"><pre><code bind:this={setupCode}>terra dev setup
terra dev</code></pre><CopyButton text={() => setupCode?.textContent?.trimEnd() ?? ''} label="Copy setup commands" /></div>
    <p>In the guest shell, try <code>git --version</code>. Press <code>Ctrl-\</code> to detach. Run <code>terra dev</code> to reconnect.</p>
    <a class="text-link" href={resolve('docs/usage/')}>Where to go from here <span aria-hidden="true">→</span></a>
  </div>
  <aside class="status-notice" aria-label="Applying recipe changes">
    <strong><span class="status-dot" aria-hidden="true"></span> Editing a recipe?</strong>
    <span>Preview changes with <code>terra dev show --diff</code>. Stop the box before applying them. <code>reconfigure</code> keeps the root filesystem. Every <code>setup</code> replaces it. <a href={resolve('docs/recipe/#applying-changes')}>Which command should I use?</a></span>
  </aside>
</section>
</div>

<div id="explore" class="home-screen">
<section class="reading-section">
  <p class="eyebrow">Keep exploring</p><h2>A little guidance goes a long way.</h2>
  <div class="reading-grid">
    <a href={resolve('commands/')}><h3>Command reference</h3><p>Find a command, flag, or example. Generated directly from the CLI.</p></a>
    <a href={resolve('docs/recipe/')}><h3>Write a recipe</h3><p>Configure resources, mounts, network access, and lifecycle hooks.</p></a>
    <a href={resolve('docs/security/')}><h3>Understand the boundary</h3><p>What Terra isolates, what it trusts, and how its devices are sandboxed.</p></a>
    <a href={resolve('skill.md')}><h3>Agent skill</h3><p>Let your agent write a recipe, set up a box and test it. For Claude Code, save as <code>.claude/skills/terra-box/SKILL.md</code>.</p></a>
  </div>
</section>
</div>

<nav class={['section-controls', { 'is-ready': isClient }]} aria-label="Page sections" inert={!isClient}>
  <button type="button" disabled={!previousSection} aria-label={previousSection ? `Previous section: ${previousSection.label}` : 'Previous section'} onclick={() => previousSection && navigateToSection(previousSection.id)}>
    <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 19V5M5 12l7-7 7 7" /></svg>
    <span>Previous</span>
  </button>
  <span class="section-position" role="status">{visibleSections[activeSectionIndex].label}<span>{activeSectionIndex + 1} / {visibleSections.length}</span></span>
  <button type="button" disabled={!nextSection} aria-label={nextSection ? `Next section: ${nextSection.label}` : 'Next section'} onclick={() => nextSection && navigateToSection(nextSection.id)}>
    <span>Next</span>
    <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 5v14M5 12l7 7 7-7" /></svg>
  </button>
</nav>
