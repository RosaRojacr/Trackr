// Private root bridge transport. Not an extension, command, HTTP listener or model tool.
import { dlopen, FFIType, ptr } from "bun:ffi";
import { closeSync, lstatSync, readFileSync, readSync, watch, writeSync, type FSWatcher } from "node:fs";
import { join } from "node:path";

const version = "trackr.context/1", maxFrame = 65535, ttl = 5000;
const presetFrame = 64 * 1024 * 1024 + 4096;
const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/;
const hex = /^[a-f0-9]{64}$/;
const obj = (v: unknown): v is Record<string,unknown> => v !== null && typeof v === "object" && !Array.isArray(v);
const keys = (o:Record<string,unknown>, wanted:readonly string[]) => Object.keys(o).length === wanted.length && wanted.every(k=>Object.hasOwn(o,k));
const id = (v:unknown): v is string => typeof v === "string" && uuid.test(v);
const short = (v:unknown): v is string => typeof v === "string" && v.length > 0 && v.length <= 512 && !/[\x00-\x1f]/.test(v);
const ticks = (pid:number) => { const stat = readFileSync(`/proc/${pid}/stat`,"utf8"); return stat.slice(stat.lastIndexOf(")")+2).split(" ")[19]; };

type Managed = {runId:string;projectId:string;taskId:string;agentId:string;attemptId:string;disclosedPrompt:string|null;ownerPublicPrompt?:boolean};
type Scope = {run_id:string|null;project_id:string;task_id:string;owner:{kind:"managed";agent_id:string}|{kind:"native";agent_id:string;occupancy_id:string;prompt_id:string}; attempt:string|null;session_id:string;instance_id:string;pid:number;start_ticks:string};
type Snapshot = {snapshot:string;stamp:{generation:number};data:unknown;valid():boolean};
type Origin = {origin_id:string;text:string};
type Window = {capacity:number|null;used:number|null;threshold:number|null;headroom:number|null;reserve:number|null;free:number|null};
type LoadedSnapshot = {
	window:Window|null;
	categories:readonly {id:string;estimate:number|null}[];
	entries:readonly {category:string;label:string;raw:string|null;timestamp_ms:number|null;estimate:number|null;tool:string|null;truncated:boolean}[];
};
type EditGuard = Readonly<{id:string;category_stamp:string;fence:string}>;
type LiveSample = {session:string;stamp:string;entries:readonly {id:string;label:string;text:string}[];edit_guards:readonly EditGuard[];snapshot:LoadedSnapshot};
type LiveEdit = {session:string;stamp:string;id?:string;text?:string};
type Policy = {revision:number;notes:{id:string;text:string}[];exclusions:{session_id:string;origin_id:string}[]};
const ownerVersion = "trackr.owner/1";
function isPolicy(d:unknown): d is Policy {
	return obj(d) && keys(d,["revision","notes","exclusions"]) && typeof d.revision==="number" && Number.isSafeInteger(d.revision) && d.revision>=0 &&
		Array.isArray(d.notes) && d.notes.length<=32 && d.notes.every(n=>obj(n) && keys(n,["id","text"]) && id(n.id) && typeof n.text==="string" && Buffer.byteLength(n.text)<=4096) &&
		new Set(d.notes.map(n=>n.id)).size===d.notes.length &&
		Array.isArray(d.exclusions) && d.exclusions.length<=64 && d.exclusions.every(e=>obj(e) && keys(e,["session_id","origin_id"]) && short(e.session_id) && short(e.origin_id));
}
type Binding = {document:Policy;instance:string;applied():Promise<void>};
type Identity = {session_id:string;instance_id:string};
export type ContextConnection = (()=>void) & {owner:boolean;enroll():Promise<void>};
export interface ContextHost {
	version:string;available():boolean;
	installOwner?(read:(session:string,origins:Origin[])=>Promise<Binding>):void;
	ownerSample?():{session:string;origins:Origin[]};
	liveSample?():LiveSample|undefined;
	saveLive?(input:LiveEdit):Promise<void>;
	exportPreset?(input:{session:string;stamp:string;policy:Policy}):unknown;
	importPreset?(input:{session:string;stamp:string;preset:unknown}):void|Promise<void>;
	ownerBranchChanged?():void;
	send(command:Managed,text:string,images:{type:"image";data:string;mimeType:string}[]):Promise<boolean>;
	notePolicyNotice?(sessionId:string,runId:string,payload:object):void;
	publish(target:Omit<Managed,"disclosedPrompt">,message:unknown,blocks:{type:"text";text:string}[]):void;
	open(scope:Scope,entries:boolean):Snapshot;
}
function isScope(v:unknown):v is Scope {
	if (!obj(v) || !keys(v,["run_id","project_id","task_id","owner","attempt","session_id","instance_id","pid","start_ticks"]) ||
		!id(v.project_id) || !id(v.task_id) || !short(v.session_id) || !id(v.instance_id) || !Number.isSafeInteger(v.pid) || !short(v.start_ticks) || !/^\d+$/.test(v.start_ticks) || !obj(v.owner)) return false;
	const o=v.owner;
	return o.kind === "managed" ? keys(o,["kind","agent_id"]) && id(o.agent_id) && id(v.attempt) && typeof v.run_id === "string" && /^[a-f0-9]{32}$/.test(v.run_id) :
		o.kind === "native" && keys(o,["kind","agent_id","occupancy_id","prompt_id"]) && short(o.agent_id) && id(o.occupancy_id) && short(o.prompt_id) && v.attempt === null && v.run_id === null;
}
const stableScope = (s:Scope) => JSON.stringify([s.run_id,s.project_id,s.task_id,s.attempt,s.session_id,s.instance_id,s.pid,s.start_ticks,
	s.owner.kind,s.owner.agent_id,s.owner.kind === "native" ? [s.owner.prompt_id,s.owner.occupancy_id] : null]);

/** Linux peer credentials on the actual connected descriptor, not socket-file ownership.
 * This uses nonblocking libc AF_UNIX directly: Bun's portable net.Socket has no
 * public SO_PEERCRED API. No synchronous read ever waits for the remote peer. */
export function installContext(config:{directory:string;backendPid?:number;backendStartTicks?:string},host:ContextHost|undefined,
	identity:()=>Identity|undefined):ContextConnection|undefined {
	if (process.platform !== "linux" || host?.version !== version || !host.available() || !Number.isSafeInteger(config.backendPid) ||
		!config.backendStartTicks || !/^\d+$/.test(config.backendStartTicks)) return;
	const backend = config.backendPid!, uid=process.geteuid?.(), selfTicks=ticks(process.pid), socketPath=join(config.directory,"context.sock");
	const addrBytes=Buffer.from(socketPath);
	if (uid === undefined || !selfTicks || addrBytes.length>=108 || ticks(backend)!==config.backendStartTicks) return;
	const libc=dlopen("libc.so.6",{
		socket:{args:[FFIType.i32, FFIType.i32, FFIType.i32],returns:FFIType.i32},
		connect:{args:[FFIType.i32,FFIType.ptr,FFIType.u32],returns:FFIType.i32},
		getsockopt:{args:[FFIType.i32,FFIType.i32,FFIType.i32,FFIType.ptr,FFIType.ptr],returns:FFIType.i32},
	});
	let disposed=false, busy=false, previous="";
	const used = new Map<string,number>();
	const peer = (fd:number) => {
		const cred=new Int32Array(3), n=new Uint32Array([cred.byteLength]);
		return libc.symbols.getsockopt(fd,1,17,ptr(cred),ptr(n))===0 && n[0]===cred.byteLength && cred[0]===backend && (cred[1]!>>>0)===uid && ticks(backend)===config.backendStartTicks;
	};
	const frames = (fd:number,fresh:()=>boolean) => {
		const readFrame=async(limit=maxFrame)=>{
			let buf=Buffer.allocUnsafe(Math.min(limit,maxFrame)), end=0;
			while (fresh() && end<limit) {
				if(end===buf.length){
					const next=Buffer.allocUnsafe(Math.min(limit,2*end));buf.copy(next);buf=next;
				}
				let n:number;
				try {n=readSync(fd,buf,end,buf.length-end,null);} catch(e) { if ((e as NodeJS.ErrnoException).code!=="EAGAIN") throw e; await Bun.sleep(limit===presetFrame?1:8); continue; }
				if (!n) throw new Error("closed");
				const i=buf.subarray(end,end+n).indexOf(10); end+=n;
				if (i!==-1) {if (i!==n-1) throw new Error("pipelined");return JSON.parse(new TextDecoder("utf-8",{fatal:true}).decode(buf.subarray(0,end-1))) as unknown;}
			}
			throw new Error("expired");
		};
		const send=async(reply:unknown,limit=maxFrame)=>{
			const wire=Buffer.from(JSON.stringify(reply)+"\n"); if(wire.length>limit) throw new Error("oversized");
			let n=0;while(n<wire.length && fresh()) {
				try {const len=writeSync(fd,wire,n,wire.length-n); if(len<=0) throw new Error("closed");n+=len;}
				catch(e){if((e as NodeJS.ErrnoException).code!=="EAGAIN") throw e;await Bun.sleep(limit===presetFrame?1:8);}
			}
			if(n!==wire.length) throw new Error("expired");
		};
		return {readFrame,send};
	};
	const serve = async(fd:number) => {
		let until=performance.now()+ttl;
		const fresh=()=>!disposed && performance.now()<until;
		const {readFrame,send}=frames(fd,fresh);
		let snapshot:Snapshot|undefined, scopeKey="", entries=false, deadline=0;
		for (const op of ["open","page","confirm"]) {
			const req=await readFrame();
			if (!obj(req) || !keys(req,["v","op","nonce","scope","deadline_ms","entries",...(op==="open"?[]:["snapshot","stamp"])]) ||
				req.v!==version || req.op!==op || !short(req.nonce) || !hex.test(req.nonce) || !isScope(req.scope) ||
				typeof req.entries!=="boolean" || typeof req.deadline_ms!=="number" || !Number.isSafeInteger(req.deadline_ms) || !peer(fd)) return;
			const {nonce,scope}=req, base={v:version,op,nonce,scope};
			try {
				const now=performance.now(), delta=req.deadline_ms-Date.now();
				if (!fresh() || delta<=0 || delta>ttl) throw new Error("expired");
				until=Math.min(until,now+delta);
				for(const [key,expiry] of used) if(expiry<=now) used.delete(key);
				if(used.has(nonce) || used.size>=256) throw new Error("denied"); used.set(nonce,now+ttl);
				const proof=identity(); if(!proof || scope.session_id!==proof.session_id || scope.instance_id!==proof.instance_id || scope.pid!==process.pid || scope.start_ticks!==selfTicks) throw new Error("wrong_owner");
				if (op==="open") {
					snapshot=host.open(scope,req.entries);scopeKey=stableScope(scope);entries=req.entries;deadline=req.deadline_ms;
				} else if(!snapshot || scopeKey!==stableScope(scope) || entries!==req.entries || req.deadline_ms!==deadline || req.snapshot!==snapshot.snapshot ||
					!obj(req.stamp) || !keys(req.stamp,["generation"]) || req.stamp.generation!==snapshot.stamp.generation) throw new Error("stale");
				if(!snapshot || !snapshot.valid()) throw new Error("stale");
				await send({...base,status:"ok",snapshot:snapshot.snapshot,stamp:snapshot.stamp,...(op==="page"?{data:snapshot.data}:{})});
			} catch(e) {
				const reason=e instanceof Error && ["busy","denied","stale","expired","wrong_owner"].includes(e.message)?e.message:"unavailable";
				await send({...base,status:reason}); return;
			}
		}
	};
	let ownerOperations=0, released=false;
	const release=()=>{if(disposed && !busy && !ownerOperations && !released){released=true;libc.close();}};
	// Authenticate every connection before sending even entry IDs. Socket inode
	// permissions are a prerequisite, not an assertion about the accepting peer.
	const dial=(name:string)=>{
		const path=join(config.directory,name), bytes=Buffer.from(path);
		const st=lstatSync(path);
		if(disposed || bytes.length>=108 || !st.isSocket() || st.uid!==uid || (st.mode&0o777)!==0o600) throw new Error("unavailable");
		const fd=libc.symbols.socket(1,1|0o4000|0o2000000,0);
		if(fd<0) throw new Error("unavailable");
		try {
			const addr=Buffer.alloc(2+bytes.length+1);new Uint16Array(addr.buffer,addr.byteOffset,1)[0]=1;bytes.copy(addr,2);
			if(libc.symbols.connect(fd,ptr(addr),addr.length)!==0 || !peer(fd)) throw new Error("denied");
			return fd;
		} catch(e){closeSync(fd);throw e;}
	};
	const current=(proof:Identity)=>{const p=identity();return !disposed && p?.session_id===proof.session_id && p.instance_id===proof.instance_id;};
	const exchange=async(proof:Identity,request:object)=>{
		if(!current(proof)) throw new Error("Owner identity unavailable");
		const fd=dial("owner-context.sock"); ownerOperations++;
		try {
			const until=performance.now()+ttl, {readFrame,send}=frames(fd,()=>performance.now()<until && current(proof));
			await send({v:ownerVersion,...request,session_id:proof.session_id,instance_id:proof.instance_id});
			const reply=await readFrame();
			if(!current(proof) || !peer(fd) || !obj(reply) || reply.v!==ownerVersion) throw new Error("Owner context unavailable");
			return reply;
		} finally {closeSync(fd);ownerOperations--;release();}
	};
	const readPolicy=async(session:string,origins:Origin[]):Promise<Binding>=>{
		const proof=identity(); if(!proof || proof.session_id!==session) throw new Error("Owner session changed");
		const reply=await exchange(proof,{op:"policy",origins});
		if(!keys(reply,["v","document"]) || !isPolicy(reply.document)) throw new Error("Owner policy unavailable");
		const document=reply.document;
		return {document,instance:proof.instance_id,applied:async()=>{
			const ack=await exchange(proof,{op:"applied",revision:document.revision});
			if(!keys(ack,["v","revision"]) || ack.revision!==document.revision) throw new Error("Owner receipt unavailable");
		}};
	};
	const owner=!!host.installOwner && !!host.ownerSample && Buffer.byteLength(join(config.directory,"owner-context.sock"))<108;
	let enrolled:string|undefined, enrolling=false, sampling=false;
	const enroll=async()=>{
		if(!owner || enrolling || disposed) return;
		enrolling=true;
		try {
			for(let i=0;i<20 && !disposed;i++){
				const proof=identity(); if(!proof) return;
				try {
					const st=lstatSync(join(config.directory,"owner-context.sock"),{bigint:true});
					const incarnation=`${proof.instance_id}:${st.dev}:${st.ino}:${st.ctimeNs}`;
					if(enrolled===incarnation)return;
					await readPolicy(proof.session_id,[]);
					if(current(proof)){enrolled=incarnation;return;}
				} catch {await Bun.sleep(100);}
			}
		} finally {enrolling=false;}
	};
	// Only this authenticated, one-shot operator socket can invoke the private
	// live host. Neither ordinary policy enrollment nor public snapshot reads
	// call liveSample, and no current-context body is sent in an enrollment.
	const serveSample=async()=>{
		const proof=identity(); if(!proof)return;
		const fd=dial("owner-sample.sock"); ownerOperations++;
		try {
			const until=performance.now()+ttl, fresh=()=>performance.now()<until && current(proof);
			const {readFrame,send}=frames(fd,fresh), limit=8*1024*1024-1;
			const origins=host.ownerSample!(); if(origins.session!==proof.session_id)return;
			await send({v:ownerVersion,op:"sample",session_id:proof.session_id,instance_id:proof.instance_id,origins:origins.origins},1024*1024-1);
			const read=await readFrame();
			if(fresh() && peer(fd) && obj(read) && keys(read,["v","op"]) && read.v===ownerVersion && read.op==="preset"){
				await send({v:ownerVersion,ready:true});
				const cmd=await readFrame(presetFrame);
				if(!fresh() || !peer(fd) || !obj(cmd) || cmd.v!==ownerVersion ||
					cmd.session!==proof.session_id || !short(cmd.stamp))return;
				const input={session:proof.session_id,stamp:cmd.stamp};
				let reply:object;
				try {
					if(cmd.op==="export_preset" && keys(cmd,["v","op","session","stamp","policy"]) && isPolicy(cmd.policy)){
						if(!host.exportPreset)throw new Error("unavailable");
						const preset=await host.exportPreset({...input,policy:cmd.policy});
						if(!obj(preset))throw new Error("invalid");
						reply={v:ownerVersion,status:"exported",preset};
					} else if(cmd.op==="import_preset" && keys(cmd,["v","op","session","stamp","preset"]) && obj(cmd.preset)){
						if(!host.importPreset)throw new Error("unavailable");
						await host.importPreset({...input,preset:cmd.preset});
						reply={v:ownerVersion,status:"imported"};
					} else throw new Error("invalid");
				} catch(e) {
					const error=e instanceof Error && ["conflict","invalid","nonportable","unavailable"].includes(e.message)?e.message:"unknown";
					reply={v:ownerVersion,status:"failed",error};
				}
				if(fresh() && peer(fd))await send(reply,presetFrame);
				return;
			}
			if(!fresh() || !peer(fd) || !obj(read) || read.v!==ownerVersion || read.op!=="read_live" ||
				!keys(read,["v","op","edit",...(Object.hasOwn(read,"if_stamp")?["if_stamp"]:[])]) || typeof read.edit!=="boolean" ||
				(Object.hasOwn(read,"if_stamp") && (read.edit || !short(read.if_stamp))))return;
			const view=()=>{
				const l=host.liveSample?.();
				return l && l.snapshot && Array.isArray(l.edit_guards) && l.session===proof.session_id ?
					{session_id:l.session,stamp:l.stamp,entries:l.entries,edit_guards:l.edit_guards,snapshot:l.snapshot} : null;
			};
			const live=read.edit && !host.saveLive ? null : view();
			if(live && typeof read.if_stamp==="string" && live.stamp===read.if_stamp){
				await send({v:ownerVersion,live:null,unchanged:live.stamp});return;
			}
			await send({v:ownerVersion,live},limit);
			if(!live || !read.edit)return;
			const edit=await readFrame();
			if(!fresh() || !peer(fd) || !obj(edit) || edit.v!==ownerVersion || edit.op!=="save_live" ||
				!keys(edit,["v","op","session_id","stamp",...(Object.hasOwn(edit,"id")?["id"]:[]),...(Object.hasOwn(edit,"text")?["text"]:[])]) ||
				edit.session_id!==proof.session_id || edit.stamp!==live.stamp ||
				(!Object.hasOwn(edit,"id") && !Object.hasOwn(edit,"text")) ||
				(Object.hasOwn(edit,"id") && !short(edit.id)) || (Object.hasOwn(edit,"text") && typeof edit.text!=="string"))return;
			try {
				await host.saveLive!({session:proof.session_id,stamp:live.stamp,
					...(typeof edit.id==="string"?{id:edit.id}:{}),...(typeof edit.text==="string"?{text:edit.text}:{})});
			} catch(e) {
				const error=e instanceof Error && ["conflict","invalid","unavailable"].includes(e.message)?e.message:"unknown";
				await send({v:ownerVersion,status:"failed",error});return;
			}
			// If anything fails after saveLive, dropping the connection is an
			// unknown outcome, not evidence the journal was left untouched.
			if(!fresh() || !peer(fd))return;
			const after=view(), currentOrigins=host.ownerSample!();
			if(!after || currentOrigins.session!==proof.session_id)return;
			await send({v:ownerVersion,status:"saved",live:after,origins:currentOrigins.origins},limit);
		} finally {closeSync(fd);ownerOperations--;release();}
	};
	// A second read (notably Exclude immediately after Read) can publish its
	// one-shot listener before the preceding reply has finished draining here.
	// Coalesce notifications, but do not drop the new socket's creation edge.
	let samplePending=false;
	const sample=async()=>{
		if(!owner || disposed)return;
		samplePending=true;
		if(sampling)return;
		sampling=true;
		try {
			while(samplePending && !disposed){
				samplePending=false;
				try {await serveSample();}
				catch { /* no live listener, stale root, or operator closed the request */ }
			}
		} finally {sampling=false;}
	};
	const connect=()=>{
		if(busy || disposed) return;
		let fd=-1;
		try {
			const stat=lstatSync(socketPath,{bigint:true});
			if(!stat.isSocket() || stat.uid!==BigInt(uid) || (stat.mode&0o777n)!==0o600n) return;
			const incarnation=`${stat.dev}:${stat.ino}:${stat.ctimeNs}`;
			if(previous===incarnation) return;
			fd=dial("context.sock");
			const connected=fd;fd=-1;previous=incarnation;busy=true;
			void serve(connected).catch(()=>{}).finally(()=>{closeSync(connected);busy=false;if(disposed)release();else connect();});
		} catch { /* absence, unsupported hosts and failed attestation expose nothing */ }
		finally {if(fd>=0) closeSync(fd);}
	};
	let watcher:FSWatcher;
	try {
		watcher=watch(config.directory,{persistent:false},(_event,name)=>{
			if(name==="context.sock")connect();
			if(name==="owner-sample.sock")void sample();
			if(name==="owner-context.sock")void enroll();
		});
	} catch {libc.close();return;}
	const close=()=>{if(disposed)return;disposed=true;watcher.close();used.clear();release();};
	watcher.on("error",close);
	try {if(owner)host.installOwner!(readPolicy);} catch(e){close();throw e;}
	connect();
	return Object.assign(close,{owner,enroll});
}
