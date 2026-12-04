/**
 * `/portfolio` is the multi-symbol backtest replay (#117). Thin on purpose, like the
 * other routes: the page is a client component driven by fetches to the axum API.
 */
import { PortfolioApp } from '@/portfolio/PortfolioApp'

export default function PortfolioPage() {
  return <PortfolioApp />
}
