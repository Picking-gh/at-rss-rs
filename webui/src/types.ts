export interface DownloaderConfig {
  type: "aria2c" | "transmission" | "qbittorrent";
  host?: string;
  port?: number | null;
  rpcPath?: string;
  token?: string;
  username?: string;
  password?: string;
  useHttps?: boolean;
  autoCleanUp?: boolean;
  downloadDir?: string;
}

export interface FilterConfig {
  include?: string[];
  exclude?: string[];
}

export interface ExtracterConfig {
  tag?: "title" | "link" | "description" | "enclosure" | "guid";
  pattern?: string;
}