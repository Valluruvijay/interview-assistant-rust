/** @type {import('tailwindcss').Config} */
export default {
  content: ['./index.html', './src/**/*.{js,ts,jsx,tsx}'],
  theme: {
    extend: {
      colors: {
        brand: {
          dark: '#020617',
          card: '#0b1120',
          card2: '#0f172a',
          border: 'rgba(255,255,255,0.08)',
          borderRich: 'rgba(255,255,255,0.12)',
          accent: '#22c55e',
          accent2: '#34d399',
          cyan: '#22d3ee',
          indigo: '#818cf8',
          violet: '#a855f7',
          text: '#f1f5f9',
          text2: '#b7c5d8',
          muted: '#7d8fa8',
        },
      },
      fontFamily: {
        sans: ['Inter', 'system-ui', 'sans-serif'],
        display: ['Sora', 'system-ui', 'sans-serif'],
      },
      animation: {
        drift: 'drift 16s ease-in-out infinite alternate',
        'drift-slow': 'drift 20s ease-in-out infinite alternate-reverse',
        float: 'float 6s ease-in-out infinite',
        'pulse-slow': 'pulse 5s cubic-bezier(0.4, 0, 0.6, 1) infinite',
        marquee: 'marquee 20s linear infinite',
        'gradient-x': 'gradient-x 8s ease infinite',
        shimmer: 'shimmer 3s linear infinite',
      },
      keyframes: {
        drift: {
          '0%': { transform: 'translate(0,0) scale(1)' },
          '100%': { transform: 'translate(40px,30px) scale(1.1)' },
        },
        float: {
          '0%, 100%': { transform: 'translateY(0)' },
          '50%': { transform: 'translateY(-16px)' },
        },
        marquee: {
          '0%': { transform: 'translateX(0)' },
          '100%': { transform: 'translateX(-50%)' },
        },
        'gradient-x': {
          '0%, 100%': { 'background-position': '0% 50%' },
          '50%': { 'background-position': '100% 50%' },
        },
        shimmer: {
          '0%': { 'background-position': '-200% 0' },
          '100%': { 'background-position': '200% 0' },
        },
      },
      backgroundImage: {
        'gradient-rich': 'linear-gradient(135deg, #22c55e 0%, #34d399 35%, #818cf8 65%, #a855f7 100%)',
        'gradient-card': 'linear-gradient(180deg, rgba(255,255,255,0.04) 0%, rgba(255,255,255,0.01) 100%)',
      },
      backdropBlur: { xs: '2px' },
    },
  },
  plugins: [],
}
