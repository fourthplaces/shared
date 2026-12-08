import test from "node:test"
import assert from "node:assert/strict"
import { orderedList, textSplice, treePatch, reduceFrame, atStep, diffTimeline, LiveViewError } from "../src/index.ts"

test("scanner applies stock changes atomically and resumes from its last applied cursor", () => {
  const codec = orderedList<number>(n=>n)
  const stock = {cursor:"aisle-A",value:[1,2]}
  const revisions = [stock.value,[3,1,2],[2,3],[2,3],[]]
  const timeline = diffTimeline(revisions,codec)!
  revisions.forEach((r,i)=>assert.deepEqual(atStep(timeline,i,codec),r))
  assert.equal(atStep(timeline,5,codec),undefined)
  assert.equal(codec.diff([1],[1]),undefined)
  const frame = {type:"patch" as const,base:stock.cursor,cursor:"aisle-B",patch:codec.diff(stock.value,[3,1,2])!}
  const next = {cursor:frame.cursor,value:[3,1,2]}
  const ready = {kind:"ready",snapshot:next}
  assert.deepEqual(reduceFrame(undefined,{type:"replace",...next}),ready)
  assert.deepEqual(reduceFrame(stock,frame,codec.apply),ready)
  assert.deepEqual(reduceFrame(next,frame,codec.apply),ready)
  assert.deepEqual(reduceFrame(next,{type:"unchanged",cursor:next.cursor}),ready)
  assert.deepEqual(reduceFrame({...stock,cursor:"wrong"},frame,codec.apply),{kind:"reset"})
  for (const splice of [{index:4,deleteCount:0,insert:[]},{index:0,deleteCount:0,insert:[1]}]) {
    assert.deepEqual(reduceFrame(stock,{...frame,patch:[splice]},codec.apply),{kind:"reset"})
  }
  assert.deepEqual(reduceFrame(next,{type:"revoke"}),{kind:"revoked"})
  assert.deepEqual(stock.value,[1,2])
  assert.equal(new LiveViewError("transport").retryable,true)
  for (const e of ["refused","unauthenticated","not_found"] as const) assert.equal(new LiveViewError(e).retryable,false)
})
test("text uses UTF-16 wire offsets and scalar boundaries", () => {
  const patch = textSplice.diff("x😀Z","x😁y")!
  assert.deepEqual(patch,{start:1,deleteCount:3,insert:"😁y"})
  assert.equal(textSplice.apply("x😀Z",patch),"x😁y")
  assert.equal(textSplice.apply("😀",{start:1,deleteCount:0,insert:""}),undefined)
})
test("tree hunks can be applied selectively and a cycle or bad index rejects the entire patch", () => {
  type Node = { id: string; value: number; children: Node[] }
  const codec = treePatch<number>()
  const n = (id: string, value: number, children: Node[] = []): Node => ({ id, value, children })
  const a = [n("a",0,[n("b",1)]),n("c",2)]
  const b = [n("b",3,[n("d",4)]),n("a",0)]
  const patch = codec.diff(a,b)!
  assert.deepEqual(new Set(patch.map(op=>op.type)),new Set(["insert","move","remove","update"]))
  assert.deepEqual(codec.apply(a,patch),b)
  assert.deepEqual(codec.apply(a,patch.filter(op=>op.type==="update")),[n("a",0,[n("b",3)]),n("c",2)])
  for (const [parent,index] of [["b",0],[null,8]] as const) {
    assert.equal(codec.apply(a,[{type:"move",id:"a",parent,index}]),undefined)
  }
  assert.deepEqual(a,[n("a",0,[n("b",1)]),n("c",2)])
})

test("removing an earlier sibling leaves surviving nodes in place", () => {
  const node = (id:string) => ({id,value:0,children:[]})
  const codec = treePatch<number>(), before = [node("a"),node("b")], after = [node("b")]
  const patch = codec.diff(before,after)!
  assert.deepEqual(patch,[{type:"remove",id:"a"}])
  assert.deepEqual(codec.apply(before,patch),after)
})

test("reduceFrame propagates truncated on replace and patch, preserves on unchanged, and omits when false", () => {
  const codec = orderedList<number>((n) => n)
  const r1 = reduceFrame(undefined, { type: "replace", cursor: "c1", value: [1, 2], truncated: true })
  assert.deepEqual(r1, { kind: "ready", snapshot: { cursor: "c1", value: [1, 2], truncated: true } })

  assert.equal(r1.kind, "ready")
  const r2 = reduceFrame(r1.snapshot, { type: "unchanged", cursor: "c2" })
  assert.deepEqual(r2, { kind: "ready", snapshot: { cursor: "c2", value: [1, 2], truncated: true } })

  assert.equal(r2.kind, "ready")
  const r3 = reduceFrame(
    r2.snapshot,
    { type: "patch", base: "c2", cursor: "c3", patch: codec.diff([1, 2], [1, 2, 3])!, truncated: false },
    codec.apply,
  )
  assert.deepEqual(r3, { kind: "ready", snapshot: { cursor: "c3", value: [1, 2, 3] } })
  assert.equal(r3.kind, "ready")
  assert.equal("truncated" in r3.snapshot, false)

  const r4 = reduceFrame(
    r3.snapshot,
    { type: "patch", base: "c3", cursor: "c4", patch: codec.diff([1, 2, 3], [1, 2, 3, 4])!, truncated: true },
    codec.apply,
  )
  assert.deepEqual(r4, { kind: "ready", snapshot: { cursor: "c4", value: [1, 2, 3, 4], truncated: true } })
})
