export interface HelloMessage {
  type: "witcode-hello";
  version: string;
  platform: string;
  arch: string;
  pid: number;
}

export interface HelloAckMessage {
  type: "witcode-hello-ack";
  version: string;
  clientId: string;
}
