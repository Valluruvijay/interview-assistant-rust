import { motion, type Variants } from 'framer-motion'
import { ArrowRight, Zap, Shield, Sparkles, Globe } from 'lucide-react'

const fadeUp: Variants = {
  hidden: { opacity: 0, y: 30 },
  visible: { opacity: 1, y: 0, transition: { duration: 0.7, ease: [0.23, 1, 0.32, 1] } },
}

const staggerContainer: Variants = {
  hidden: { opacity: 0 },
  visible: {
    opacity: 1,
    transition: { staggerChildren: 0.14, delayChildren: 0.1 },
  },
}

const hoverLift = {
  whileHover: { y: -8, scale: 1.02 },
  whileTap: { scale: 0.98 },
} as const

function BrandLink() {
  return (
    <a
      href="#"
      className="flex items-center gap-2 text-brand-text font-display font-bold tracking-tight text-lg no-underline decoration-none"
    >
      <span className="text-brand-accent font-black">T</span>alently<span className="text-brand-accent2"> AI</span>
    </a>
  )
}

function Nav() {
  return (
    <nav className="fixed top-0 left-0 right-0 z-50 border-b border-white/5 bg-brand-dark/70 backdrop-blur-2xl transition-all">
      <div className="max-w-7xl mx-auto px-6 h-18 flex items-center justify-between">
        <BrandLink />
        <div className="hidden lg:flex items-center gap-10 text-sm font-semibold text-brand-text2 uppercase tracking-wider">
          <a href="#features" className="hover:text-brand-accent2 transition-colors">Features</a>
          <a href="#how-it-works" className="hover:text-brand-accent2 transition-colors">How it works</a>
          <a href="#customer-stories" className="hover:text-brand-accent2 transition-colors">Customer stories</a>
          <a href="#faq" className="hover:text-brand-accent2 transition-colors">FAQ</a>
        </div>
        <div className="flex items-center gap-4">
          <a href="#get-started" className="px-5 py-2.5 text-sm font-bold text-brand-dark bg-gradient-to-br from-brand-accent via-brand-accent2 to-brand-indigo rounded-full shadow-[0_0_28px_rgba(34,197,94,0.5)] hover:scale-[1.03] transition-transform whitespace-nowrap">
            Get started
          </a>
        </div>
      </div>
    </nav>
  )
}

function Blob({ className, style }: { className?: string; style?: React.CSSProperties }) {
  return (
    <div
      className={`absolute -z-10 rounded-full blur-[100px] opacity-50 pointer-events-none ${className ?? ''}`}
      style={style}
      aria-hidden="true"
    />
  )
}

function Hero() {
  return (
    <section className="relative pt-36 pb-24 lg:pt-56 lg:pb-32 overflow-hidden">
      <div className="absolute inset-0 -z-10">
        <Blob className="w-[720px] h-[720px] bg-brand-accent/18 top-[-240px] left-[-140px]" style={{ animation: 'drift 17s ease-in-out infinite alternate' }} />
        <Blob className="w-[640px] h-[640px] bg-brand-indigo/12 top-[-120px] right-[-110px]" style={{ animation: 'drift-slow 22s ease-in-out infinite alternate-reverse', animationDelay: '-7s' }} />
        <Blob className="w-[560px] h-[560px] bg-brand-violet/10 bottom-[-100px] left:[45%]" style={{ animation: 'drift 19s ease-in-out infinite alternate', animationDelay: '-4s' }} />
        <div className="absolute inset-0 pointer-events-none" style={{ backgroundImage: 'linear-gradient(rgba(255,255,255,0.025) 1px, transparent 1px), linear-gradient(90deg, rgba(255,255,255,0.025) 1px, transparent 1px)', backgroundSize: '50px 50px' }} />
      </div>
      <div className="max-w-5xl mx-auto px-6 text-center relative z-10">
        <motion.div
          className="inline-flex items-center gap-8 bg-white/4 border border-white/8 px-6 py-2.5 rounded-full backdrop-blur-md mb-10"
          variants={fadeUp}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          <span className="text-brand-accent font-black text-[11px] uppercase tracking-widest">Invisible interview copilot</span>
          <div className="w-px h-5 bg-white/20" />
          <span className="text-brand-text2 text-[11px] font-medium">No per-hour fees &middot; Your own API key &middot; Offline RAG</span>
        </motion.div>
        <motion.h1
          className="text-[52px] lg:text-[80px] font-black tracking-tight leading-[1.02] mb-8"
          variants={fadeUp}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          Interviews answered{' '}
          <span className="text-transparent bg-gradient-to-br from-brand-accent via-brand-cyan to-brand-violet bg-clip-text">
            like they&apos;re yours.
          </span>
        </motion.h1>
        <motion.p
          className="text-lg lg:text-xl text-brand-text2 max-w-2xl mx-auto mb-12 leading-relaxed"
          variants={fadeUp}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          Talently listens to your live interview and streams spoken-style answers through an
          invisible overlay, grounded in your own resume and notes via a local RAG knowledge base.
          Everything runs on your machine — no subscriptions, no credits, no per-hour billing.
        </motion.p>
        <motion.div
          className="flex flex-col sm:flex-row items-center justify-center gap-5 mb-16"
          variants={fadeUp}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          <a href="#get-started" className="px-9 py-5 text-sm font-bold text-brand-dark bg-gradient-to-br from-brand-accent via-brand-accent2 to-brand-indigo rounded-2xl shadow-[0_0_40px_rgba(34,197,94,0.6)] hover:scale-[1.04] transition-all duration-300 whitespace-nowrap">
            Get started &nbsp;<ArrowRight size={17} className="ml-2" />
          </a>
          <a href="#features" className="px-9 py-5 text-sm font-bold text-brand-text bg-white/5 border border-white/10 rounded-2xl hover:bg-white/10 hover:border-brand-accent/50 transition-all duration-300">See features</a>
        </motion.div>
        <motion.div
          className="flex items-center justify-center gap-14 text-brand-muted text-[11px] font-medium uppercase tracking-widest"
          variants={fadeUp}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          <div className="flex items-center gap-3"><div className="w-2 h-2 rounded-full bg-brand-accent animate-pulse" /><span>Local RAG retrieval &lt;2ms</span></div>
          <div className="flex items-center gap-3"><div className="w-2 h-2 rounded-full bg-brand-accent animate-pulse" style={{ animationDelay: '0.2s' }} /><span>Offline STT on-device</span></div>
          <div className="flex items-center gap-3"><div className="w-2 h-2 rounded-full bg-brand-accent animate-pulse" style={{ animationDelay: '0.4s' }} /><span>Win32 stealth overlay</span></div>
        </motion.div>
      </div>
    </section>
  )
}

function FeatureCard({ icon: Icon, title, body }: { icon: React.FC<{ className?: string }>; title: string; body: string }) {
  return (
    <motion.div
      {...hoverLift}
      className="relative overflow-hidden rounded-2xl p-8 border border-white/8 bg-white/4 backdrop-blur-md hover:border-brand-accent/60 transition-all duration-400 group"
    >
      <div className="absolute inset-0 bg-gradient-to-b from-transparent to-white/2 opacity-0 group-hover:opacity-100 transition-opacity duration-300 pointer-events-none" />
      <div className="relative z-10">
        <div className="w-13 h-13 rounded-2xl bg-white/8 flex items-center justify-center mb-7 group-hover:bg-brand-accent group-hover:text-brand-dark transition-colors shadow-[0_0_20px_rgba(34,197,94,0.3)]">
          <Icon className="w-7 h-7" />
        </div>
        <h3 className="text-brand-text font-display font-bold text-lg mb-3">{title}</h3>
        <p className="text-brand-text2 text-sm leading-relaxed">{body}</p>
      </div>
    </motion.div>
  )
}

function Features() {
  const features = [
    {
      icon: Zap,
      title: 'Zero-lag voice stream',
      body: 'WASAPI 20ms PCM audio with instant dispatch. Transcription feeds straight into the answer stream so replies land in sync with the interviewer.',
    },
    {
      icon: Shield,
      title: 'Invisible stealth overlay',
      body: 'Always-on-top answer card with Win32 capture-shield affinity — invisible to screen recorders while you interview.',
    },
    {
      icon: Sparkles,
      title: 'Local RAG knowledge base',
      body: 'Upload your resume and notes. A hybrid BM25+ vector index retrieves the right passage in under 2ms per turn, fully offline.',
    },
  ]
  return (
    <section id="features" className="py-28 lg:py-40 relative border-y border-white/5 bg-white/3">
      <div className="max-w-7xl mx-auto px-6">
        <div className="text-center mb-20">
          <motion.h2 className="text-[38px] lg:text-[56px] font-display font-black tracking-tight mb-6 text-transparent bg-gradient-to-br from-white via-brand-text2 to-brand-accent bg-clip-text">
            Built to help you land the offer
          </motion.h2>
          <motion.p className="text-brand-text2 max-w-2xl mx-auto text-lg leading-relaxed">Every layer is built for the interview room: speed, privacy, and answers grounded in your own story.</motion.p>
        </div>
        <motion.div
          className="grid md:grid-cols-3 gap-6"
          variants={staggerContainer}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          {features.map((f, i) => (
            <motion.div key={i} variants={fadeUp} initial="hidden" whileInView="visible" viewport={{ once: true }}>
              <FeatureCard {...f} />
            </motion.div>
          ))}
        </motion.div>
      </div>
    </section>
  )
}

function Steps() {
  const steps = [
    { n: '01', title: 'Upload your docs', body: 'Drop your resume, notes, and interview materials. They are parsed and indexed locally into your knowledge base.' },
    { n: '02', title: 'Start the interview', body: 'Launch the stealth overlay. Talently listens to the interviewer through low-latency on-device transcription.' },
    { n: '03', title: 'Answer with confidence', body: 'Retrieved context from your docs is blended into spoken-style answers streamed to your overlay in real time.' },
  ]
  return (
    <section id="how-it-works" className="py-28 lg:py-40 relative">
      <div className="max-w-7xl mx-auto px-6">
        <div className="text-center mb-20">
          <motion.h2 className="text-[38px] lg:text-[56px] font-display font-black tracking-tight mb-6 text-transparent bg-gradient-to-br from-white via-brand-text2 to-brand-accent bg-clip-text">
            From upload to spoken answer
          </motion.h2>
        </div>
        <motion.div
          className="grid md:grid-cols-3 gap-8"
          variants={staggerContainer}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          {steps.map((s, i) => (
            <motion.div key={i} variants={fadeUp} initial="hidden" whileInView="visible" viewport={{ once: true }} className="relative overflow-hidden rounded-2xl p-8 border border-white/8 bg-white/4 backdrop-blur-md">
              <div className="absolute -top-5 left-1/2 -translate-x-1/2 w-12 h-12 rounded-full bg-gradient-to-br from-brand-accent via-brand-accent2 to-brand-indigo text-brand-dark flex items-center justify-center font-bold text-sm shadow-[0_0_24px_rgba(34,197,94,0.5)]">{s.n}</div>
              <h3 className="text-brand-text font-display font-bold text-lg mb-3 mt-8">{s.title}</h3>
              <p className="text-brand-text2 text-sm leading-relaxed">{s.body}</p>
            </motion.div>
          ))}
        </motion.div>
      </div>
    </section>
  )
}

function Testimonial({ quote, name, role }: { quote: string; name: string; role: string }) {
  return (
    <motion.div {...hoverLift} className="relative overflow-hidden rounded-2xl p-8 border border-white/8 bg-white/4 backdrop-blur-md">
      <div className="absolute top-6 right-6 w-10 h-10 rounded-full bg-brand-accent/10 flex items-center justify-center text-brand-accent"><Sparkles size={18} /></div>
      <p className="text-brand-text2 text-sm leading-relaxed mb-7 italic">"{quote}"</p>
      <div className="flex items-center gap-4">
        <div className="w-11 h-11 rounded-full bg-gradient-to-br from-brand-accent via-brand-cyan to-brand-violet flex items-center justify-center text-brand-dark font-bold text-xs shadow-[0_0_16px_rgba(34,197,94,0.4)]">{name.charAt(0)}</div>
        <div>
          <div className="text-brand-text font-medium text-sm">{name}</div>
          <div className="text-brand-muted text-[11px] uppercase tracking-wider">{role}</div>
        </div>
      </div>
    </motion.div>
  )
}

function CustomerStories() {
  const stories = [
    { quote: 'The answers landed in my overlay before I even finished thinking. Grounded in my own resume, not generic AI.', name: 'M. R.', role: 'Backend Engineer' },
    { quote: 'Completely offline. No per-hour fees, no credits burning. Just my docs and my voice.', name: 'S. L.', role: 'Engineering Manager' },
    { quote: 'Stealth overlay worked perfectly — invisible to the interviewer, crystal clear to me.', name: 'J. K.', role: 'Senior SWE' },
  ]
  return (
    <section id="customer-stories" className="py-28 lg:py-40 relative border-y border-white/5 bg-white/3">
      <div className="max-w-6xl mx-auto px-6">
        <div className="text-center mb-18">
          <motion.h2 className="text-[38px] lg:text-[56px] font-display font-black tracking-tight mb-6 text-transparent bg-gradient-to-br from-white via-brand-text2 to-brand-accent bg-clip-text">
            What engineers are saying
          </motion.h2>
          <motion.p className="text-brand-text2 max-w-xl mx-auto text-lg">Real interviews, real answers.</motion.p>
        </div>
        <motion.div
          className="grid md:grid-cols-3 gap-6"
          variants={staggerContainer}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          {stories.map((s, i) => (
            <motion.div key={i} variants={fadeUp} initial="hidden" whileInView="visible" viewport={{ once: true }}>
              <Testimonial {...s} />
            </motion.div>
          ))}
        </motion.div>
      </div>
    </section>
  )
}

function CTA() {
  return (
    <section id="get-started" className="py-28 lg:py-40 relative overflow-hidden">
      <div className="absolute inset-0 -z-10 bg-[url('data:image/svg+xml;utf8,<svg xmlns=%22http://www.w3.org/2000/svg%22 viewBox=%220 0 100 100%22><circle cx=%2250%22 cy=%2250%22 r=%222%22 fill=%22%2322c55e%22 opacity=%220.08%22/></svg>')] [background-size:16px_16px] [mask-image:radial-gradient(ellipse_80%_60%_at_50%_-20%2C_black_30%2C_transparent_75%)] [mask-image:-webkit-radial-gradient(ellipse_80%_60%_at_50%_-20%2C_black_30%2C_transparent_75%)]" />
      <div className="max-w-3xl mx-auto px-6 text-center relative z-10">
        <motion.div
          className="relative overflow-hidden rounded-3xl p-10 md:p-18 border border-brand-accent/20 bg-gradient-to-b from-white/6 to-transparent shadow-[0_0_56px_rgba(34,197,94,0.12)]"
          variants={fadeUp}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          <motion.h2 className="text-[34px] lg:text-[44px] font-display font-bold tracking-tight mb-6 text-transparent bg-gradient-to-br from-white via-brand-accent to-brand-cyan bg-clip-text">
            Ready to interview on your terms?
          </motion.h2>
          <motion.p className="text-brand-text2 text-lg mb-10">Download Talently AI for macOS or Windows. Everything runs locally — your docs, your voice, your answers.</motion.p>
          <motion.div
            className="flex flex-col sm:flex-row items-center justify-center gap-5"
            variants={fadeUp}
            initial="hidden"
            whileInView="visible"
            viewport={{ once: true }}
          >
            <a href="#" className="px-10 py-5 text-sm font-bold text-brand-dark bg-gradient-to-br from-brand-accent via-brand-accent2 to-brand-indigo rounded-2xl shadow-[0_0_40px_rgba(34,197,94,0.5)] hover:scale-[1.03] transition-transform duration-300 whitespace-nowrap">
              Download app &nbsp;<ArrowRight size={17} className="ml-2" />
            </a>
            <a href="#" className="px-10 py-5 text-sm font-bold text-brand-text bg-white/5 border border-white/10 rounded-2xl hover:bg-white/10 transition-all duration-300">Join waitlist</a>
          </motion.div>
        </motion.div>
      </div>
    </section>
  )
}

function FAQ() {
  const faqs = [
    { q: 'Is Talently really offline?', a: 'Retrieval and transcription run locally on your machine. You bring your own API key for the LLM provider you choose.' },
    { q: 'What documents can I upload?', a: 'PDF, DOCX, PPTX, XLSX, HTML, CSV, and plain text files are parsed into your local knowledge base.' },
    { q: 'Will the interviewer see it?', a: 'No. The stealth overlay uses Win32 capture shielding so it stays invisible to screen recorders while remaining visible to you.' },
    { q: 'Is there a per-hour charge?', a: 'No. There are no credits, no subscriptions, and no per-hour billing. You use your own LLM API key.' },
  ]
  return (
    <section id="faq" className="py-28 lg:py-40 border-y border-white/5">
      <div className="max-w-3xl mx-auto px-6">
        <div className="text-center mb-18">
          <motion.h2 className="text-[38px] lg:text-[56px] font-display font-black tracking-tight mb-6 text-transparent bg-gradient-to-br from-white via-brand-text2 to-brand-accent bg-clip-text">
            Questions?
          </motion.h2>
        </div>
        <motion.div
          className="space-y-5"
          variants={staggerContainer}
          initial="hidden"
          whileInView="visible"
          viewport={{ once: true }}
        >
          {faqs.map((f, i) => (
            <motion.div key={i} variants={fadeUp} initial="hidden" whileInView="visible" viewport={{ once: true }} className="rounded-2xl p-7 border border-white/8 bg-white/4 backdrop-blur-md">
              <div className="text-brand-text font-medium text-sm mb-3">{f.q}</div>
              <p className="text-brand-text2 text-sm leading-relaxed">{f.a}</p>
            </motion.div>
          ))}
        </motion.div>
      </div>
    </section>
  )
}

function Footer() {
  return (
    <footer className="py-16 border-t border-white/5 bg-brand-dark">
      <div className="max-w-7xl mx-auto px-6 flex flex-col lg:flex-row items-center justify-between gap-8 text-[11px] text-brand-muted uppercase tracking-widest">
        <BrandLink />
        <div className="flex gap-12">
          <a href="#" className="hover:text-brand-accent2 transition-colors">Privacy</a>
          <a href="#" className="hover:text-brand-accent2 transition-colors">Terms</a>
          <a href="#" className="hover:text-brand-accent2 transition-colors">Contact</a>
        </div>
        <div className="flex items-center gap-10">
          <Globe className="w-3.5 h-3.5 text-brand-accent" />
          <span className="text-brand-text2">Built for engineers</span>
        </div>
      </div>
    </footer>
  )
}

export default function App() {
  return (
    <div className="min-h-screen bg-brand-dark text-brand-text selection:bg-brand-accent/30">
      <Nav />
      <main>
        <Hero />
        <Features />
        <Steps />
        <CustomerStories />
        <CTA />
        <FAQ />
      </main>
      <Footer />
    </div>
  )
}
