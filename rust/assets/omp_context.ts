// Private root bridge transport. Not an extension, command, HTTP listener or model tool.
import { dlopen, FFIType, ptr } from "bun:ffi";
import { createPublicKey, randomBytes, verify } from "node:crypto";
import { closeSync, lstatSync, readFileSync, readSync, watch, writeSync, type FSWatcher } from "node:fs";
import { join } from "node:path";

const version = "trackr.context/1", maxFrame = 65535, ttl = 5000;
const reconnectVersion = "trackr.context-reconnect/1";
const presetFrame = 64 * 1024 * 1024 + 4096;
const inputEditFrame = 2 * 1024 * 1024;
const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/;
const hex = /^[a-f0-9]{64}$/;
const obj = (v: unknown): v is Record<string,unknown> => v !== null && typeof v === "object" && !Array.isArray(v);
const keys = (o:Record<string,unknown>, wanted:readonly string[]) => Object.keys(o).length === wanted.length && wanted.every(k=>Object.hasOwn(o,k));
const id = (v:unknown): v is string => typeof v === "string" && uuid.test(v);
const short = (v:unknown): v is string => typeof v === "string" && v.length > 0 && v.length <= 512 && !/[\x00-\x1f]/.test(v);
function birth(pid:number):string|undefined {
	try {
		const stat=readFileSync(`/proc/${pid}/stat`,"utf8"), end=stat.lastIndexOf(")");
		const fields=stat.slice(end+2).split(" "), start=fields[19];
		if(end<0 || !start || !/^\d+$/.test(start))throw new Error("Uncertain process identity");
		return fields[0]==="Z" || fields[0]==="X" ? undefined : start;
	}
	catch (e) {
		if (["ENOENT","ESRCH"].includes((e as NodeJS.ErrnoException).code ?? "")) return undefined;
		throw e;
	}
}

type Managed = {runId:string;projectId:string;taskId:string;agentId:string;attemptId:string;disclosedPrompt:string|null;ownerPublicPrompt?:boolean;requestBodyStart?:number};
type Scope = {run_id:string|null;project_id:string;task_id:string;owner:{kind:"managed";agent_id:string}|{kind:"native";agent_id:string;occupancy_id:string;prompt_id:string}; attempt:string|null;session_id:string;instance_id:string;pid:number;start_ticks:string};
type Snapshot = {snapshot:string;stamp:{generation:number};data:unknown;valid():boolean};
type Origin = {origin_id:string;text:string};
type Window = {capacity:number|null;used:number|null;threshold:number|null;headroom:number|null;reserve:number|null;free:number|null};
type LoadedSnapshot = {
	window:Window|null;
	categories:readonly {id:string;estimate:number|null}[];
	entries:readonly {category:string;label:string;raw:string|null;timestamp_ms:number|null;estimate:number|null;tool:string|null;truncated:boolean}[];
	// Omitted by older hosts. Private file bytes are never part of task grant pages.
	local_sources?:readonly {id:string;kind:"current_file"|"bundled_template";category:string;label:string;raw:string}[];
};
type EditGuard = Readonly<{id:string;category_stamp:string;fence:string}>;
type LiveSample = {session:string;stamp:string;entries:readonly {id:string;label:string;text:string}[];edit_guards:readonly EditGuard[];
	leaf_bindings?:readonly {entry_index:number;target_id:"message_tip"|"context_notes"}[];snapshot:LoadedSnapshot;request_inputs?:unknown};
type LiveEdit = {session:string;stamp:string;id?:string;text?:string};
type RequestEdit = {revision:string;id:string;action:"replace"|"exclude"|"restore";text?:string;media?:{mime:string;data:string}};
function requestEdit(v:unknown):v is RequestEdit {
	if (!obj(v) || !short(v.revision) || !short(v.id)) return false;
	if (v.action==="exclude" || v.action==="restore") return keys(v,["revision","id","action"]);
	if (v.action!=="replace") return false;
	if (keys(v,["revision","id","action","text"])) return typeof v.text==="string" && Buffer.byteLength(v.text)<=256*1024;
	return keys(v,["revision","id","action","media"]) && obj(v.media) && keys(v.media,["mime","data"]) &&
		short(v.media.mime) && typeof v.media.data==="string" && v.media.data.length<=4*Math.ceil(1024*1024/3);
}
type Policy = {revision:number;notes:{id:string;text:string}[];exclusions:{session_id:string;origin_id:string}[]};
const ownerVersion = "trackr.owner/1";
function isPolicy(d:unknown): d is Policy {
	return obj(d) && keys(d,["revision","notes","exclusions"]) && typeof d.revision==="number" && Number.isSafeInteger(d.revision) && d.revision>=0 &&
		Array.isArray(d.notes) && d.notes.length<=32 && d.notes.every(n=>obj(n) && keys(n,["id","text"]) && id(n.id) && typeof n.text==="string" && Buffer.byteLength(n.text)<=4096) &&
		new Set(d.notes.map(n=>n.id)).size===d.notes.length &&
		Array.isArray(d.exclusions) && d.exclusions.length<=64 && d.exclusions.every(e=>obj(e) && keys(e,["session_id","origin_id"]) && short(e.session_id) && short(e.origin_id));
}
type Binding = {document:Policy;instance:string;ownerGeneration?:string;applied():Promise<void>};
type Identity = {session_id:string;instance_id:string};
export type ContextConnection = (()=>void) & {owner:boolean;requestInputs:boolean;reconnect:boolean;enroll():Promise<void>};
export type AlmaProfile = {server:string;sha256:string;node?:string;math_reference?:string;probe_packages?:string};
export interface ContextHost {
	version:string;available():boolean;
	ownerReconnectScopes?:true;
	installMcpConnect?(issue:()=>Record<string,string>|undefined,permitted:()=>boolean):void;
	connectAlma?(profile:AlmaProfile,current:()=>boolean):Promise<void>;
	installOwner?(read:(session:string,origins:Origin[])=>Promise<Binding>,allowSourceRead:()=>boolean):void;
	ownerSample?():{session:string;origins:Origin[]};
	liveSample?(options?:{requestInputs:true}):LiveSample|undefined;
	requestObservation?(instance:string,policyRevision:number):{session:string;request_inputs:unknown;valid():boolean}|undefined;
	editRequestInput?(input:RequestEdit & {session:string;stamp:string}):void|Promise<void>;
	appendRequestDirectives?(base:string[],directives:string[]):string[];
	noteAskDeclaration?(native:object,definition:object):void;
	saveBoundLive?(input:LiveEdit):Promise<void>;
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
export function installContext(config:{directory:string;backendPid?:number;backendStartTicks?:string;contextVerifyKey?:string},host:ContextHost|undefined,
	identity:()=>Identity|undefined, allowSourceRead:()=>boolean,
	beginTipEdit?:()=>((removed:boolean)=>void)):ContextConnection|undefined {
	if (process.platform !== "linux" || host?.version !== version || !host.available() || !Number.isSafeInteger(config.backendPid) ||
		!config.backendStartTicks || !/^\d+$/.test(config.backendStartTicks)) return;
	const backend = config.backendPid!, uid=process.geteuid?.(), selfTicks=birth(process.pid), socketPath=join(config.directory,"context.sock");
	const addrBytes=Buffer.from(socketPath);
	if (uid === undefined || !selfTicks || addrBytes.length>=108 || birth(backend)!==config.backendStartTicks) return;
	// RFC 8410 Ed25519 SubjectPublicKeyInfo: algorithm identifier followed by the raw key.
	if(config.contextVerifyKey!==undefined && (typeof config.contextVerifyKey!=="string" || !hex.test(config.contextVerifyKey)))return;
	const verifier = host.ownerReconnectScopes===true && config.contextVerifyKey ? createPublicKey({
		key:Buffer.from("302a300506032b6570032100"+config.contextVerifyKey,"hex"),format:"der",type:"spki",
	}) : undefined;
	const libc=dlopen("libc.so.6",{
		socket:{args:[FFIType.i32, FFIType.i32, FFIType.i32],returns:FFIType.i32},
		connect:{args:[FFIType.i32,FFIType.ptr,FFIType.u32],returns:FFIType.i32},
		getsockopt:{args:[FFIType.i32,FFIType.i32,FFIType.i32,FFIType.ptr,FFIType.ptr],returns:FFIType.i32},
	});
	let disposed=false, busy=false, previous="";
	const used = new Map<string,number>();
	const peerPid = (fd:number) => {
		const cred=new Int32Array(3), n=new Uint32Array([cred.byteLength]);
		if(libc.symbols.getsockopt(fd,1,17,ptr(cred),ptr(n))!==0 || n[0]!==cred.byteLength || (cred[1]!>>>0)!==uid)return;
		const pid=cred[0]!; return pid>0 ? pid : undefined;
	};
	const originalPeer = (fd:number) => peerPid(fd)===backend && birth(backend)===config.backendStartTicks;
	let ownerPin = {pid:backend,start:config.backendStartTicks};
	let signedFor:Identity|undefined;
	const current=(proof:Identity)=>{const p=identity();return !disposed && p?.session_id===proof.session_id && p.instance_id===proof.instance_id;};
	const peer = (fd:number) => peerPid(fd)===ownerPin.pid && birth(ownerPin.pid)===ownerPin.start && (!signedFor || current(signedFor));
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
		const send=async(reply:unknown,limit=maxFrame,confirm?:()=>boolean)=>{
			const wire=Buffer.from(JSON.stringify(reply)+"\n"); if(wire.length>limit) throw new Error("oversized");
			// The authenticated reader accepts only newline-terminated frames. If
			// source custody changes while a large observation drains, never commit it.
			const end=confirm?wire.length-1:wire.length;
			let n=0;while(n<wire.length && fresh()) {
				if(n===end && confirm && (!confirm() || !fresh()))throw new Error("revoked");
				try {const len=writeSync(fd,wire,n,(n===end?wire.length:end)-n); if(len<=0) throw new Error("closed");n+=len;}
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
				typeof req.entries!=="boolean" || typeof req.deadline_ms!=="number" || !Number.isSafeInteger(req.deadline_ms) || !originalPeer(fd)) return;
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
	const connectSocket=(name:string)=>{
		const path=join(config.directory,name), bytes=Buffer.from(path);
		const st=lstatSync(path);
		if(disposed || bytes.length>=108 || !st.isSocket() || st.uid!==uid || (st.mode&0o777)!==0o600) throw new Error("unavailable");
		const fd=libc.symbols.socket(1,1|0o4000|0o2000000,0);
		if(fd<0) throw new Error("unavailable");
		try {
			const addr=Buffer.alloc(2+bytes.length+1);new Uint16Array(addr.buffer,addr.byteOffset,1)[0]=1;bytes.copy(addr,2);
			if(libc.symbols.connect(fd,ptr(addr),addr.length)!==0) throw new Error("unavailable");
			return fd;
		} catch(e){closeSync(fd);throw e;}
	};
	const dial=(name:string)=>{
		const fd=connectSocket(name);
		try {
			if (!(name==="context.sock" ? originalPeer(fd) : peer(fd))) throw new Error("denied");
			return fd;
		} catch(e){closeSync(fd);throw e;}
	};
	// A changed PID is not a credential. Authenticate the same connected process
	// before disclosing even the session ID. Never transfer the task/control pin.
	const reconnect=async(proof:Identity)=>{
		if(!verifier || disposed)return false;
		const fd=connectSocket("ctx-rekey.sock"); ownerOperations++;
		try {
			const pid=peerPid(fd), start=pid && birth(pid);
			if(!pid || !start)return false;
			if(birth(ownerPin.pid)===ownerPin.start && (pid!==ownerPin.pid || start!==ownerPin.start))return false;
			const until=performance.now()+ttl, fresh=()=>performance.now()<until && current(proof);
			const {readFrame,send}=frames(fd,fresh), nonce=randomBytes(32).toString("hex");
			await send({v:reconnectVersion,nonce},512);
			const receipt=await readFrame(512);
			if(!fresh() || peerPid(fd)!==pid || birth(pid)!==start || !obj(receipt) || !keys(receipt,["v","signature"]) ||
				receipt.v!==reconnectVersion || typeof receipt.signature!=="string" || !/^[a-f0-9]{128}$/.test(receipt.signature))return false;
			const transcript=JSON.stringify([reconnectVersion,nonce,proof.session_id,proof.instance_id,process.pid,selfTicks,pid,start]);
			if(!verify(null,Buffer.from(transcript),verifier,Buffer.from(receipt.signature,"hex")))return false;
			ownerPin={pid,start}; signedFor={session_id:proof.session_id,instance_id:proof.instance_id}; return true;
		} finally {closeSync(fd);ownerOperations--;release();}
	};
	// A replacement backend can restore the question heartbeat well before it
	// publishes this root's sockets. Wait for the signed enrollment and its
	// empty policy read, never for a path alone. No request has been sent yet.
	let pendingEnrollment:PromiseWithResolvers<void>|undefined;
	const waitForEnrollment=()=>{
		if(pendingEnrollment)return pendingEnrollment.promise;
		const pending=pendingEnrollment=Promise.withResolvers<void>();
		const timer=setTimeout(()=>pending.reject(new Error(
			"Trackr couldn't reconnect to this session's Context. No request was sent."
		)),45000);
		return pending.promise.finally(()=>{clearTimeout(timer);pendingEnrollment=undefined;});
	};
	const exchange=async(proof:Identity,request:object,providerRead=false)=>{
		if(!current(proof)) throw new Error("Owner identity unavailable");
		let fd:number;
		try {fd=dial("owner-context.sock");}
		catch(e){
			const absent=(e as NodeJS.ErrnoException).code==="ENOENT";
			if(!providerRead || !verifier || disposed || (!absent && birth(ownerPin.pid)===ownerPin.start))throw e;
			await waitForEnrollment();
			if(!current(proof))throw new Error("Owner session changed");
			fd=dial("owner-context.sock");
		}
		ownerOperations++;
		try {
			const until=performance.now()+ttl, {readFrame,send}=frames(fd,()=>performance.now()<until && current(proof));
			await send({v:ownerVersion,...request,session_id:proof.session_id,instance_id:proof.instance_id});
			const reply=await readFrame();
			if(!current(proof) || !peer(fd) || !obj(reply) || reply.v!==ownerVersion) throw new Error("Owner context unavailable");
			return reply;
		} finally {closeSync(fd);ownerOperations--;release();}
	};
	let nativeOwner:Identity|undefined;
	const readPolicy=async(session:string,origins:Origin[],providerRead=false):Promise<Binding>=>{
		let proof=identity();
		if(!proof && providerRead && verifier && !disposed && birth(ownerPin.pid)!==ownerPin.start){
			await waitForEnrollment();
			proof=identity();
		}
		if(!proof || proof.session_id!==session) throw new Error("Owner session changed");
		const reply=await exchange(proof,{op:"policy",origins},providerRead);
		if(!keys(reply,["v","document"]) || !isPolicy(reply.document)) throw new Error("Owner policy unavailable");
		const document=reply.document;
		// The question registration fences in-flight dispatch. Native overlays
		// belong to the same surviving session only across an authenticated rekey.
		if(verifier && (!signedFor || nativeOwner?.session_id!==session))nativeOwner=proof;
		return {document,instance:proof.instance_id,ownerGeneration:nativeOwner?.instance_id,applied:async()=>{
			const ack=await exchange(proof,{op:"applied",revision:document.revision});
			if(!keys(ack,["v","revision"]) || ack.revision!==document.revision) throw new Error("Owner receipt unavailable");
		}};
	};
	const owner=!!host.installOwner && !!host.ownerSample && Buffer.byteLength(join(config.directory,"owner-context.sock"))<108;
	let enrolled:string|undefined, enrolling=false, enrollmentPending=false, sampling=false;
	let enrollmentRetry:NodeJS.Timeout|undefined, enrollmentDelay=100;
	// On restart the listener can be published before the native question heartbeat
	// is valid again. Retry only interrupted proof/empty policy reads, not a bad
	// signature, a different live peer, or an edit. No provider or task traffic.
	const retryEnrollment=()=>{
		if(disposed || enrollmentRetry)return;
		enrollmentRetry=setTimeout(()=>{enrollmentRetry=undefined;void enroll();},enrollmentDelay);
		enrollmentRetry.unref(); enrollmentDelay=Math.min(enrollmentDelay*2,5000);
	};
	const enroll=async()=>{
		if(!owner || disposed)return;
		if(enrolling){enrollmentPending=true;return;}
		clearTimeout(enrollmentRetry);enrollmentRetry=undefined;
		const proof=identity(); if(!proof)return;
		enrolling=true;
		try {
			if(birth(ownerPin.pid)!==ownerPin.start || (signedFor && !current(signedFor))){
				try { if(!await reconnect(proof))return; }
				catch(e){
					if(e instanceof Error && (e.message==="closed" || e.message==="expired" ||
						(e as NodeJS.ErrnoException).code==="ECONNRESET"))retryEnrollment();
					return;
				}
			}
			const st=lstatSync(join(config.directory,"owner-context.sock"),{bigint:true});
			if(!st.isSocket() || st.uid!==BigInt(uid) || (st.mode&0o777n)!==0o600n)return;
			const incarnation=`${proof.instance_id}:${st.dev}:${st.ino}:${st.ctimeNs}`;
			if(enrolled===incarnation)return;
			// Listener publication can precede its ledger/heartbeat becoming
			// attestable. There is no second filesystem event when that happens.
			// Retry only this authenticated empty policy read, never a write,
			// sample, provider request or applied acknowledgement.
			try {await readPolicy(proof.session_id,[]);}
			catch {
				retryEnrollment();
				return;
			}
			if(current(proof)){enrolled=incarnation;enrollmentDelay=100;pendingEnrollment?.resolve();}
		} catch { /* absent endpoint: wait for its publication, not an idle timer */ }
		finally {
			enrolling=false;
			if(enrollmentPending){enrollmentPending=false;void enroll();}
		}
	};
	// Only this authenticated, one-shot operator socket can invoke the private
	// live host. Neither ordinary policy enrollment nor public snapshot reads
	// call liveSample, and no current-context body is sent in an enrollment.
	const serveSample=async()=>{
		const proof=identity(); if(!proof)return;
		const fd=dial("owner-sample.sock"); ownerOperations++;
		try {
			const until=performance.now()+ttl, fresh=()=>performance.now()<until && current(proof);
			const {readFrame,send}=frames(fd,fresh);
			const origins=host.ownerSample!(); if(origins.session!==proof.session_id)return;
			const canObserve=typeof host.requestObservation==="function" && typeof host.editRequestInput==="function";
			await send({v:ownerVersion,op:"sample",session_id:proof.session_id,instance_id:proof.instance_id,origins:origins.origins,
				...(canObserve?{request_observation:true}:{})},1024*1024-1);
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
			const observe=canObserve && obj(read) && read.op==="read_request_observation/1" && read.edit===false &&
				typeof read.policy_revision==="number" && Number.isSafeInteger(read.policy_revision) && read.policy_revision>=0;
			const rich = observe || obj(read) && read.op==="read_live_inputs/1" && typeof host.editRequestInput==="function";
			const limit = (rich ? 16 : 8)*1024*1024-1;
			if(!fresh() || !peer(fd) || !obj(read) || read.v!==ownerVersion ||
				!keys(read,["v","op","edit",...(observe?["policy_revision"]:[]),...(Object.hasOwn(read,"if_stamp")?["if_stamp"]:[])]) || typeof read.edit!=="boolean" ||
				(!rich && read.op!==(read.edit ? "read_live_bound/1" : "read_live")) ||
				(Object.hasOwn(read,"if_stamp") && (read.edit || !short(read.if_stamp))))return;
			const view=()=>{
				const l=rich ? host.liveSample?.({requestInputs:true}) : host.liveSample?.();
				if(!l || !l.snapshot || !Array.isArray(l.edit_guards) || l.session!==proof.session_id)return null;
				const capable=typeof host.saveBoundLive==="function" && Array.isArray(l.leaf_bindings);
				if(read.edit && !capable)return null;
				// Pass the independently authorized bytes through. Without a bound host,
				// Rust keeps the old witnesses solely for its read-only storage-client view.
				return {session_id:l.session,stamp:l.stamp,snapshot:l.snapshot,entries:l.entries,edit_guards:l.edit_guards,
					...(capable?{leaf_bindings:l.leaf_bindings}:{}), ...(rich && l.request_inputs!==undefined ? {request_inputs:l.request_inputs}:{})};
			};
			const live=view();
			if(live && typeof read.if_stamp==="string" && live.stamp===read.if_stamp){
				await send({v:ownerVersion,live:null,unchanged:live.stamp});return;
			}
			if(!live && observe){
				const sample=host.requestObservation!(proof.instance_id,read.policy_revision as number);
				if(sample && sample.session===proof.session_id){
					await send({v:ownerVersion,live:null,observation:{session_id:sample.session,request_inputs:sample.request_inputs}},limit,
						()=>peer(fd) && sample.valid());
					return;
				}
			}
			await send({v:ownerVersion,live},limit);
			if(!live || !read.edit)return;
			const edit=await readFrame(rich ? inputEditFrame : maxFrame);
			if(!fresh() || !peer(fd) || !obj(edit) || edit.v!==ownerVersion || edit.session_id!==proof.session_id || edit.stamp!==live.stamp)return;
			try {
				if(rich && edit.op==="edit_request_input" && keys(edit,["v","op","session_id","stamp","request_edit"]) && requestEdit(edit.request_edit)) {
					await host.editRequestInput!({...edit.request_edit, session:proof.session_id, stamp:live.stamp});
				} else if(edit.op==="save_live" && keys(edit,["v","op","session_id","stamp",...(Object.hasOwn(edit,"id")?["id"]:[]),...(Object.hasOwn(edit,"text")?["text"]:[])]) &&
					(typeof edit.id==="string" || typeof edit.text==="string") && (!Object.hasOwn(edit,"id") || short(edit.id)) &&
					(!Object.hasOwn(edit,"text") || typeof edit.text==="string") && (typeof edit.text!=="string" || Buffer.byteLength(edit.text)<=16*1024)) {
					const commitTip = edit.id === "message_tip" ? beginTipEdit?.() : undefined;
					await host.saveBoundLive!({session:proof.session_id,stamp:live.stamp,
						...(typeof edit.id==="string"?{id:edit.id}:{}),...(typeof edit.text==="string"?{text:edit.text}:{})});
					commitTip?.(edit.text === undefined);
				} else return;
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
			if(name==="owner-context.sock" || name==="ctx-rekey.sock")void enroll();
		});
	} catch {libc.close();return;}
	const close=()=>{
		if(disposed)return;
		disposed=true;
		pendingEnrollment?.reject(new Error("Owner session changed"));
		clearTimeout(enrollmentRetry);watcher.close();used.clear();release();
	};
	watcher.on("error",close);
	try {if(owner)host.installOwner!((session,origins)=>readPolicy(session,origins,true),allowSourceRead);} catch(e){close();throw e;}
	connect();
	return Object.assign(close,{owner,requestInputs:owner && typeof host.editRequestInput==="function",reconnect:owner && !!verifier,enroll});
}
